//! Blocks with a scope of their own. The templates are based on those of the project's own test.
#![cfg(feature = "loop_controls")]

use minijinja::{context, Environment};

fn render(source: &str) -> String {
    let mut env = Environment::new();
    env.add_template("page.html", source).unwrap();
    env.get_template("page.html")
        .unwrap()
        .render(context! {})
        .unwrap()
}

#[test]
fn autoescape_has_a_scope() {
    assert_eq!(
        render(
            "{% set x = 1 %}{% autoescape false %}{% set x = 2 %}{% set y = 3 %}{{ x }}{{ y }}\
             {% endautoescape %}|{{ x }}|{% if y is undefined %}gone{% endif %}"
        ),
        "23|1|gone"
    );
}

#[test]
fn filter_has_a_scope() {
    assert_eq!(
        render("{% set x = 1 %}{% filter upper %}{% set x = 'a' %}{{ x }}{% endfilter %}|{{ x }}"),
        "A|1"
    );
}

#[test]
fn set_block_has_a_scope() {
    assert_eq!(
        render("{% set x = 1 %}{% set text %}{% set x = 2 %}{{ x }}{% endset %}{{ text }}|{{ x }}"),
        "2|1"
    );
    // The block's own variable is set outside, where the block stands.
    assert_eq!(
        render("{% set x = 1 %}{% set x %}{% set x = 2 %}{{ x }}0{% endset %}{{ x }}"),
        "20"
    );
}

#[test]
fn blocks_still_see_what_is_outside() {
    assert_eq!(
        render(
            "{% set x = 1 %}{% autoescape false %}{{ x }}{% filter upper %}a{{ x }}\
             {% endfilter %}{% endautoescape %}"
        ),
        "1A1"
    );
}

#[test]
fn break_leaves_autoescape() {
    assert_eq!(
        render(
            "{% set x = 1 %}{% for i in [0, 1] %}{{ i }}{% autoescape false %}{% set x = 2 %}\
             {% break %}{% endautoescape %}{% endfor %}|{{ x }}|{{ '<' }}"
        ),
        "0|1|&lt;"
    );
}

#[test]
fn continue_leaves_nested_blocks() {
    assert_eq!(
        render(
            "{% set x = 1 %}{% for i in [0, 1] %}{{ i }}{% with %}{% filter upper %}{% set y %}a\
             {% continue %}{% endset %}{% endfilter %}{% endwith %}{% endfor %}|{{ x }}"
        ),
        "01|1"
    );
}

#[test]
fn break_leaves_with() {
    assert_eq!(
        render(
            "{% set x = 1 %}{% for i in [0, 1, 2] %}{% with x = i %}{% if x == 1 %}{% break %}\
             {% endif %}{{ x }}{% endwith %}{% endfor %}|{{ x }}"
        ),
        "0|1"
    );
}

#[test]
fn only_the_blocks_inside_the_loop_are_left() {
    assert_eq!(
        render(
            "{% autoescape false %}{% for i in [0, 1] %}{% filter upper %}a{% if i %}{% break %}\
             {% endif %}{% endfilter %}{% endfor %}{{ '<' }}{% endautoescape %}{{ '<' }}"
        ),
        "A<&lt;"
    );
}
