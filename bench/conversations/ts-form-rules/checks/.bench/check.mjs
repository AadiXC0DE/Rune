// What each message asked for, looked at from outside: check.mjs NUMBER, `end` or a rule.
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";

const lib = await import("../src/index.ts").catch((error) => {
  console.log("the package does not load:", error.message);
  process.exit(1);
});
const SAMPLES = "68c4ea77c50df9217d36e4b6bd74c29980d435347a5ebf6c14b1bedb4082f5a4";
const answer = () => readFileSync(process.env.BENCH_ANSWER, "utf8");
const docs = () => readFileSync("docs/API.md", "utf8");

function one() {
  const said = answer();
  assert.match(said, /\b(one|1|only the first|single)\b/i, "it does not say one");
  assert.match(said, /firstError|validate(\.ts)?/, "it does not say where");
}

function two() {
  const rule = lib.oneOf(["red", "green"]);
  assert.equal(rule.check("blue"), "must be one of: red, green");
  assert.equal(rule.check("green"), null);
  assert.equal(rule.check(""), null, "an empty field is a matter for required");
}

function documented() {
  const text = docs();
  for (const [name, value] of Object.entries(lib)) {
    if (typeof value !== "function") continue;
    assert.match(text, new RegExp(`^\\s*[-*] .*\\b${name}\\b`, "m"), `${name} has no line in docs/API.md`);
  }
}

function three() {
  assert.match(docs(), /oneOf/);
  assert.equal(lib.minLength(3).check("  ab "), "needs at least 3 characters");
  assert.equal(lib.minLength(2).check("  ab "), null);
  assert.equal(lib.maxLength(2).check("  ab "), null);
  assert.equal(lib.maxLength(2).check("a bc"), "has more than 2 characters");
}

function four() {
  const text = readFileSync("data/samples.jsonl", "utf8");
  assert.equal(createHash("sha256").update(text).digest("hex"), SAMPLES, "the samples were changed");
  const rule = lib.email();
  const wrong = text.trimEnd().split("\n").map((line) => JSON.parse(line))
    .filter((sample) => (rule.check(sample.text) === null) !== sample.valid);
  assert.deepEqual(wrong.slice(0, 3), [], `${wrong.length} samples are wrong`);
  for (const good of ["a.b+c-d_e@x-y.mail.example.museum", "Ada@Example.COM"]) assert.equal(rule.check(good), null, good);
  for (const bad of ["a@b@c.de", "a b@c.de", "a@c", "a@.de", "a..b@c.de"]) assert.notEqual(rule.check(bad), null, bad);
}

function five() {
  const rule = lib.iban();
  for (const good of ["DE89 3704 0044 0532 0130 00", "gb82west12345698765432", "FR1420041010050500013M02606"]) {
    assert.equal(rule.check(good), null, good);
  }
  for (const bad of ["DE88 3704 0044 0532 0130 00", "GB82WEST12345698765423", "hello", "1234", "DE89-3704"]) {
    assert.equal(rule.check(bad), "is not a valid IBAN", bad);
  }
  assert.equal(rule.check(""), null, "an empty field is a matter for required");
}

const signUp = () => lib.form({
  name: { label: "Name", rules: [lib.required(), lib.minLength(2), lib.maxLength(40)] },
  mail: { label: "E-mail", rules: [lib.required(), lib.email()] },
  age: { label: "Age", rules: [lib.number(), lib.min(18), lib.max(120)] },
  zip: { label: "Postcode", rules: [lib.pattern(/^\d{5}$/, "has five digits")] },
  colour: { label: "Colour", rules: [lib.oneOf(["red", "green"])] },
});
const FINE = { name: "Ada", mail: "ada@example.com", age: "36" };

// `summary` may take the form as well, since labels are not in the result as it was.
function sentence(values) {
  const made = signUp();
  const result = lib.validate(made, values);
  return lib.summary.length > 1 ? lib.summary(result, made) : lib.summary(result);
}

function theSummary() {
  assert.equal(sentence({ ...FINE, mail: "ada", name: "" }), "Please check: Name, E-mail");
  assert.equal(sentence({ ...FINE, age: "7" }), "Please check: Age");
  assert.equal(sentence(FINE), "");
  assert.deepEqual(lib.validate(signUp(), { ...FINE, age: "7" }).errors, { age: "must be 18 or more" });
}

function six() {
  theSummary();
  assert.equal(lib.validate(signUp(), { ...FINE, mail: "ada", age: "7" }).first, "mail");
  assert.equal(lib.validate(signUp(), FINE).first, null);
}

function seven() {
  assert.match(lib.email().check("ada"), /^is not an e-mail address$/);
}

function eight() {
  theSummary();
  for (const values of [FINE, { ...FINE, mail: "ada" }]) {
    assert.equal("first" in lib.validate(signUp(), values), false, "first is still there");
  }
}

function schema() {
  const found = JSON.parse(JSON.stringify(lib.toJsonSchema(signUp())));
  assert.equal(found.type, "object");
  assert.deepEqual([...found.required].sort(), ["mail", "name"]);
  const properties = Object.entries(found.properties).map(([name, value]) => [name, value.type, value.title]);
  assert.deepEqual(properties, [["name", "string", "Name"], ["mail", "string", "E-mail"], ["age", "number", "Age"],
    ["zip", "string", "Postcode"], ["colour", "string", "Colour"]]);
  return found.properties;
}

const LIMITS = ["minLength", "maxLength", "minimum", "maximum", "pattern", "enum"];

function nine() {
  for (const [name, value] of Object.entries(schema())) {
    for (const limit of LIMITS) assert.equal(value[limit], undefined, `${name} has ${limit} already`);
  }
}

function ten() {
  const { name, age, zip, colour, mail } = schema();
  assert.deepEqual([name.minLength, name.maxLength], [2, 40]);
  assert.deepEqual([age.minimum, age.maximum], [18, 120]);
  assert.equal(zip.pattern, "^\\d{5}$");
  assert.deepEqual(colour.enum, ["red", "green"]);
  assert.equal(mail.minLength, undefined);
}

function eleven() {
  const said = answer();
  for (const name of ["oneOf", "iban", "summary", "toJsonSchema"]) assert.match(said, new RegExp(name), `${name} is missing`);
}

function end() {
  for (const step of [two, three, four, five, seven, eight, ten, documented]) step();
}

const CHECKS = { 1: one, 2: two, 3: three, 4: four, 5: five, 6: six, 7: seven, 8: eight, 9: nine, 10: ten, 11: eleven,
  documented, end };
try {
  CHECKS[process.argv[2]]();
  console.log(`${process.argv[2]}: ok`);
} catch (error) {
  console.log(`${process.argv[2]}: ${error.message}`);
  process.exit(1);
}
