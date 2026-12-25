# box

Our recipes, in one text file.

```sh
python3 -m box list
python3 -m box show Pancakes
python3 -m box find lemon cake
python3 -m box shop Pancakes "Lemon cake"
python3 -m box plan --days 5
python3 -m box check other.txt
```

The file is `box.txt`, or the one that `BOX_FILE` names.

## The file

    # Pancakes
    serves: 4
    time: 25
    - 250 g flour
    - 500 ml milk
    - 3 eggs
    - salt
    > Mix everything and let it rest.
    > Fry in butter.

A `#` begins a recipe. `serves` is needed, `time` is in minutes and can be left out. An ingredient
begins with `-`: an amount, a unit and a name, or an amount and a name, or only a name. A step
begins with `>`. There is one empty line between two recipes.

## Units

Weights are g and kg, volumes are ml, cl, l, tsp and tbsp. The shopping list adds up what can be
added up, and leaves the rest in lines of its own.

## Tests

```sh
python3 -m unittest discover -s tests
```
