import type { Rule } from "eslint";

export const rule: Rule.RuleModule = {
	create(context) {
		return {
			ExpressionStatement(node) {
				const reachable: boolean = context.sourceCode.isReachable(node);
				const end: boolean = context.sourceCode.isEndReachable(node);

				if (!reachable && !end) {
					context.report({ node, message: "Unreachable." });
				}
			},
		};
	},
};
