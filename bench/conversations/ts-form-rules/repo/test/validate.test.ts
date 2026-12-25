import assert from "node:assert/strict";
import { test } from "node:test";
import { form, minLength, number, required, validate } from "../src/index.ts";

const order = form({
  name: { label: "Name", rules: [required(), minLength(2)] },
  amount: { label: "Amount", rules: [required(), number()] },
  note: { label: "Note", rules: [] },
});

test("everything is fine", () => {
  const result = validate(order, { name: "Ada", amount: "3" });
  assert.equal(result.ok, true);
  assert.deepEqual(result.errors, {});
});

test("each field says one thing that is wrong", () => {
  const result = validate(order, { name: "A", amount: "" });
  assert.equal(result.ok, false);
  assert.deepEqual(result.errors, { name: "needs at least 2 characters", amount: "is required" });
});

test("a form is looked at when it is made", () => {
  assert.throws(() => form({ name: { label: " ", rules: [] } }), /needs a label/);
  assert.throws(() => form({ name: { label: "Name", rules: [required(), required()] } }), /required twice/);
});
