package yqlib

import "testing"

// Most of these are from the project's own tests of the change.
var deletePathsScenarios = []expressionScenario{
	{
		description: "two elements",
		skipDoc:     true,
		document:    "[a, b, c, d]",
		expression:  "delpaths([[0], [2]])",
		expected: []string{
			"D0, P[], (!!seq)::[b, d]\n",
		},
	},
	{
		description: "in the other order",
		skipDoc:     true,
		document:    "[a, b, c, d]",
		expression:  "delpaths([[2], [0]])",
		expected: []string{
			"D0, P[], (!!seq)::[b, d]\n",
		},
	},
	{
		description: "paths from the path operator",
		skipDoc:     true,
		document:    "[keep1, drop1, keep2, drop2, keep3]",
		expression:  "delpaths([.[] | select(. == \"drop*\") | path])",
		expected: []string{
			"D0, P[], (!!seq)::[keep1, keep2, keep3]\n",
		},
	},
	{
		description: "the same path twice",
		skipDoc:     true,
		document:    "[a, b, c, d]",
		expression:  "delpaths([[1], [1], [2]])",
		expected: []string{
			"D0, P[], (!!seq)::[a, d]\n",
		},
	},
	{
		description: "two names of one element",
		skipDoc:     true,
		document:    "[a, b, c, d]",
		expression:  "delpaths([[-2], [2]])",
		expected: []string{
			"D0, P[], (!!seq)::[a, b, d]\n",
		},
	},
	{
		description: "an element and what is in it",
		skipDoc:     true,
		document:    "[[a, b], c, d]",
		expression:  "delpaths([[0], [0, 1]])",
		expected: []string{
			"D0, P[], (!!seq)::[c, d]\n",
		},
	},
	{
		description: "what is in an element and the element",
		skipDoc:     true,
		document:    "[[a, b], c, d]",
		expression:  "delpaths([[0, 1], [0]])",
		expected: []string{
			"D0, P[], (!!seq)::[c, d]\n",
		},
	},
	{
		description: "nested, with repetitions",
		skipDoc:     true,
		document:    "{x: [[a, b, c], d, e], y: f, z: g}",
		expression:  "delpaths([[\"y\"], [\"x\", 0, 0], [\"x\", 1], [\"y\"], [\"x\", 0, 0], [\"x\", 1]])",
		expected: []string{
			"D0, P[], (!!map)::{x: [[b, c], e], z: g}\n",
		},
	},
	{
		description: "paths that lead nowhere",
		skipDoc:     true,
		document:    "{a: [b, c]}",
		expression:  "delpaths([[\"x\"], [\"a\", 0], [\"x\", 1], [\"a\", 0]])",
		expected: []string{
			"D0, P[], (!!map)::{a: [c]}\n",
		},
	},
	{
		description: "the empty path",
		skipDoc:     true,
		document:    "[a, b, c, d]",
		expression:  "delpaths([[0], [], [0]])",
		expected: []string{
		},
	},
	{
		description: "no path",
		skipDoc:     true,
		document:    "[a, b, c, d]",
		expression:  "delpaths([])",
		expected: []string{
			"D0, P[], (!!seq)::[a, b, c, d]\n",
		},
	},
	{
		description: "two documents",
		skipDoc:     true,
		document:    "[a, b, c, d]",
		document2:   "[e, f, g, h]",
		expression:  "delpaths([[1], [2]])",
		expected: []string{
			"D0, P[], (!!seq)::[a, d]\n",
			"D0, P[], (!!seq)::[e, h]\n",
		},
	},
	{
		description: "two whole documents",
		skipDoc:     true,
		document:    "[a, b, c, d]",
		document2:   "[e, f]",
		expression:  "delpaths([[]])",
		expected: []string{
		},
	},
	{
		description: "del with the same element twice",
		skipDoc:     true,
		document:    "[a, b, c, d]",
		expression:  "del(.[1], .[1])",
		expected: []string{
			"D0, P[], (!!seq)::[a, c, d]\n",
		},
	},
	{
		description: "del with two names of one element",
		skipDoc:     true,
		document:    "[a, b, c, d]",
		expression:  "del((.[] | select(. == \"b\" or . == \"c\")), .[-3])",
		expected: []string{
			"D0, P[], (!!seq)::[a, d]\n",
		},
	},
	{
		description: "del of an element and the document",
		skipDoc:     true,
		document:    "[a, b, c, d]",
		expression:  "del(.[0], .)",
		expected: []string{
		},
	},
	{
		description: "del of two documents",
		skipDoc:     true,
		document:    "a: fast",
		document2:   "a: slow",
		expression:  "del(.)",
		expected: []string{
		},
	},
}

func TestDeletePathsScenarios(t *testing.T) {
	for i := range deletePathsScenarios {
		tt := deletePathsScenarios[i]
		t.Run(tt.description, func(t *testing.T) {
			testScenario(t, &tt)
		})
	}
}
