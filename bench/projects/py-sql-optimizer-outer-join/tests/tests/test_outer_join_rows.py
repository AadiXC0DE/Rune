"""An optimized query returns the rows of the original, whatever it looks like."""

import sqlite3
import unittest

from sqlglot import exp, optimizer, parse_one

SCHEMA = {"x": {"a": "INT", "b": "INT"}, "y": {"b": "INT", "c": "INT"}}
ROWS = {"x": [(1, 1), (2, 2), (3, None), (4, 9)], "y": [(2, 20), (3, None), (7, 70), (9, 0)]}

# Queries of the project's own tests of the change.
QUERIES = {
    "constant": "SELECT x.a, q.c FROM x LEFT JOIN (SELECT y.b, 1 AS c FROM y) AS q ON x.a = q.b",
    "coalesce": "SELECT x.a, q.c FROM x LEFT JOIN (SELECT y.b, COALESCE(y.c, 0) AS c FROM y) AS q ON x.a = q.b",
    "case": "SELECT x.a, q.c FROM x LEFT JOIN (SELECT y.b, CASE WHEN y.c IS NULL THEN 0 ELSE y.c END AS c FROM y) AS q ON x.a = q.b",
    "is null": "SELECT x.a, q.c FROM x LEFT JOIN (SELECT y.b, y.c IS NULL AS c FROM y) AS q ON x.a = q.b",
    "or true": "SELECT x.a, q.c FROM x LEFT JOIN (SELECT y.b, y.c = 1 OR TRUE AS c FROM y) AS q ON x.a = q.b",
    "nested": "SELECT x.a, q.c FROM x LEFT JOIN (SELECT y.b, COALESCE(y.c, 0) + 1 AS c FROM y) AS q ON x.a = q.b",
    "right": "SELECT q.a, y.c FROM (SELECT x.b, 1 AS a FROM x) AS q RIGHT JOIN y ON q.b = y.b",
    "full": "SELECT p.a, q.c FROM (SELECT x.b, 1 AS a FROM x) AS p FULL JOIN (SELECT y.b, COALESCE(y.c, 0) AS c FROM y) AS q ON p.b = q.b",
    "later right": "SELECT q.c FROM x JOIN (SELECT y.b, 1 AS c FROM y) AS q ON x.a = q.b RIGHT JOIN y AS r ON x.a = r.b",
    "later full": "SELECT q.c FROM x JOIN (SELECT y.b, 1 AS c FROM y) AS q ON x.a = q.b FULL JOIN y AS r ON x.a = r.b",
    "only in where": "SELECT x.a FROM x LEFT JOIN (SELECT y.b, 1 AS c FROM y) AS q ON x.a = q.b WHERE q.c IS NULL",
    "cte": "WITH cte AS (SELECT y.b, 1 AS c FROM y) SELECT x.a, q.c FROM x LEFT JOIN cte AS q ON x.a = q.b",
    # These were right before and have to stay so.
    "plain column": "SELECT x.a, q.c FROM x LEFT JOIN (SELECT y.b, y.c FROM y) AS q ON x.a = q.b",
    "preserved side": "SELECT q.a, y.c FROM (SELECT x.b, 1 AS a FROM x) AS q LEFT JOIN y ON q.b = y.b",
    "inner": "SELECT x.a, q.c FROM x JOIN (SELECT y.b, COALESCE(y.c, 0) AS c FROM y) AS q ON x.a = q.b",
}


def rows(sql):
    base = sqlite3.connect(":memory:")
    for table, columns in SCHEMA.items():
        base.execute("CREATE TABLE %s (%s)" % (table, ", ".join("%s INT" % c for c in columns)))
        base.executemany("INSERT INTO %s VALUES (?, ?)" % table, ROWS[table])
    return sorted(base.execute(sql).fetchall(), key=repr)


def optimize(sql):
    return optimizer.optimize(parse_one(sql, read="sqlite"), schema=SCHEMA, dialect="sqlite")


class TestOuterJoinRows(unittest.TestCase):
    def test_rows_stay_the_same(self):
        for name, sql in QUERIES.items():
            with self.subTest(name):
                self.assertEqual(rows(optimize(sql).sql(dialect="sqlite")), rows(sql))

    def test_merges_where_nothing_can_go_wrong(self):
        for name in ("plain column", "inner"):
            with self.subTest(name):
                self.assertEqual(len(list(optimize(QUERIES[name]).find_all(exp.Select))), 1)
