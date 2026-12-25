/** One thing that has to be true of a field. */
export interface Rule {
  /** What kind of rule it is, for code that has to tell them apart. */
  kind: string;
  /** Says what is wrong with a text, or null when nothing is. */
  check(text: string): string | null;
}

export interface Field {
  /** What a person reads beside the field. */
  label: string;
  rules: Rule[];
}

export interface Form {
  fields: Record<string, Field>;
}

/** What was filled in, by the name of the field. A field that is missing is empty. */
export type Values = Record<string, string | undefined>;

export interface Result {
  ok: boolean;
  /** What is wrong, by the name of the field. Fields that are fine are not in here. */
  errors: Record<string, string>;
}
