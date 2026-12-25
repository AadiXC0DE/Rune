"""The command line."""

import argparse
import os
import sys
from pathlib import Path

from box import textfile
from box.plan import plan
from box.recipe import show_ingredient
from box.shop import shopping_list


class UserError(Exception):
    """Something the person at the keyboard has to know."""


def box_path():
    return Path(os.environ.get("BOX_FILE") or "box.txt")


def load():
    path = box_path()
    if not path.exists():
        return []
    return textfile.parse(path.read_text(encoding="utf-8"))


def pick(recipes, name):
    """The recipe with a name, upper and lower case being the same."""
    for recipe in recipes:
        if recipe.name.lower() == name.lower():
            return recipe
    raise UserError("there is no recipe %s" % name)


def run_list(args):
    for recipe in sorted(load(), key=lambda recipe: recipe.name.lower()):
        print(recipe.name)


def run_show(args):
    recipe = pick(load(), args.name)
    print(recipe.name)
    print("for %d people%s" % (recipe.serves, "" if recipe.time is None else ", %d minutes" % recipe.time))
    for item in recipe.ingredients:
        print("  " + show_ingredient(item))
    for number, step in enumerate(recipe.steps, 1):
        print("%d. %s" % (number, step))


def run_find(args):
    for recipe in load():
        if all(word.lower() in recipe.words() for word in args.words):
            print(recipe.name)


def run_shop(args):
    recipes = load()
    print("\n".join(shopping_list([pick(recipes, name) for name in args.names])))


def run_plan(args):
    recipes = load()
    if not recipes:
        raise UserError("there are no recipes to choose from")
    for day, recipe in enumerate(plan(recipes, args.days, args.seed), 1):
        print("day %d: %s" % (day, recipe.name))


def run_add(args):
    """Adds the recipes of another file, those we have already left out."""
    recipes = load()
    known = {recipe.name.lower() for recipe in recipes}
    fresh = [r for r in textfile.parse(Path(args.file).read_text(encoding="utf-8")) if r.name.lower() not in known]
    box_path().write_text(textfile.write(recipes + fresh), encoding="utf-8")
    print("%d recipes added" % len(fresh))


def run_check(args):
    problems = []
    recipes = textfile.parse(Path(args.file).read_text(encoding="utf-8"), problems)
    for problem in problems:
        print("%s, %s" % (args.file, problem))
    if problems:
        print("%d problems in %d recipes" % (len(problems), len(recipes)))
        return 1
    print("fine, %d recipes" % len(recipes))


def build_parser():
    parser = argparse.ArgumentParser(prog="box", description="Our recipes, in one text file.")
    commands = parser.add_subparsers(dest="command", required=True)

    def command(name, run, about):
        sub = commands.add_parser(name, help=about)
        sub.set_defaults(run=run)
        return sub

    command("list", run_list, "the names of all recipes")
    command("show", run_show, "one recipe").add_argument("name")
    command("find", run_find, "recipes with these words").add_argument("words", nargs="*")
    command("shop", run_shop, "a shopping list for some recipes").add_argument("names", nargs="+")
    command("add", run_add, "take the recipes of another file into the box").add_argument("file")
    command("check", run_check, "whether a file can be read").add_argument("file")
    planned = command("plan", run_plan, "what we eat in the next days")
    planned.add_argument("--days", type=int, default=7)
    planned.add_argument("--seed", type=int, help="draw the same plan again")
    return parser


def main(argv=None):
    args = build_parser().parse_args(argv)
    try:
        return args.run(args) or 0
    except (UserError, textfile.Problem, OSError) as error:
        print("box: %s" % error, file=sys.stderr)
        return 1
