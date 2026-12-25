# form-rules

The rules for our forms, in one place for the app and the website. It has no dependencies, and Node
runs the TypeScript as it is.

```ts
import { email, form, required, validate } from "form-rules";

const signUp = form({
  name: { label: "Name", rules: [required()] },
  mail: { label: "E-mail", rules: [required(), email()] },
});
validate(signUp, { name: "Ada", mail: "ada@" });
// { ok: false, errors: { mail: "is not an e-mail adress" } }
```

`docs/API.md` lists all functions for the people who do not read code.

## Tests

```sh
node --test
```
