# What each function does

For the support team. The messages are what a person sees below the field.

## Rules

- `required()`: something has to be filled in. Message: `is required`
- `minLength(n)`: at least n characters. Message: `needs at least n characters`
- `maxLength(n)`: at most n characters. Message: `has more than n characters`
- `pattern(expression, message)`: has to match a pattern. The message is given with it
- `email()`: has to look like an e-mail address. Message: `is not an e-mail adress`
- `number()`: has to be a number, with a point or a comma. Message: `is not a number`
- `min(n)`: a number that is n or more. Message: `must be n or more`
- `max(n)`: a number that is n or less. Message: `must be n or less`

## Forms

- `form(fields)`: puts fields with their labels and rules together to a form
- `validate(form, values)`: checks what was filled in and says what is wrong with each field
- `parseNumber(text)`: the number in a text, as `number` understands it
