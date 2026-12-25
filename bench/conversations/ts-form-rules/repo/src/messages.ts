/** Everything a person gets to read, in one place for the translators. */
export const messages = {
  required: () => "is required",
  minLength: (least: number) => `needs at least ${least} characters`,
  maxLength: (most: number) => `has more than ${most} characters`,
  email: () => "is not an e-mail adress",
  number: () => "is not a number",
  min: (least: number) => `must be ${least} or more`,
  max: (most: number) => `must be ${most} or less`,
};
