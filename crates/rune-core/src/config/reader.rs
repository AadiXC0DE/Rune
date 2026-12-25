//! Fills the settings structs from parsed TOML.
//!
//! The parser's own deserializer looks for every kind of value at every field,
//! and a copy of it is compiled for each type of field. This one looks for what
//! the field takes, and leaves the rest to one shared refusal. It reads the same
//! files and says the same about a mistake, with one exception: a table written
//! as a list of its values without their names is refused.

use std::fmt;
use std::ops::Range;

use serde::de::value::StringDeserializer;
use serde::de::{
    self, DeserializeOwned, DeserializeSeed, Deserializer, Error as _, Expected,
    IntoDeserializer as _, MapAccess, SeqAccess, Unexpected, Visitor,
};
use toml::Spanned;
use toml::de::{DeArray, DeTable, DeValue, ValueDeserializer};

/// The name under which a date is handed over, which `toml::Value` looks for.
const DATE_KEY: &str = "$__toml_private_datetime";

/// Reads text into settings. An error shows its line.
pub fn from_text<T: DeserializeOwned>(text: &str) -> Result<T, toml::de::Error> {
    from_table(DeTable::parse(text)?).map_err(|mut err| {
        err.set_input(Some(text));
        err
    })
}

/// Reads parsed text into settings. An error knows its place, not the text.
pub fn from_table<T: DeserializeOwned>(table: Spanned<DeTable<'_>>) -> Result<T, toml::de::Error> {
    let span = table.span();
    from_value(Spanned::new(span, DeValue::Table(table.into_inner())))
}

/// Reads one value of parsed text, as [`from_table`] reads all of it.
pub fn from_value<T: DeserializeOwned>(value: Spanned<DeValue<'_>>) -> Result<T, toml::de::Error> {
    let whole = value.span();
    T::deserialize(Reader(value)).map_err(|problem| {
        let (message, at) = *problem.0;
        placed(&message, at.unwrap_or(whole))
    })
}

/// The parser's error for a message and a place. Only the parser can set the
/// place, so it is made to read a value that stands there and is always refused.
fn placed(message: &str, at: Range<usize>) -> toml::de::Error {
    struct Refused<'a>(&'a str);

    impl Visitor<'_> for Refused<'_> {
        type Value = toml::de::Error;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(self.0)
        }

        fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
            Err(E::custom(self.0))
        }
    }

    let value = ValueDeserializer::from(Spanned::new(at, DeValue::Boolean(false)));
    value
        .deserialize_any(Refused(message))
        .unwrap_or_else(|err| err)
}

/// What is wrong, and where if that is known yet.
#[derive(Debug)]
struct Problem(Box<(String, Option<Range<usize>>)>);

impl Problem {
    /// Notes the place, unless a more exact one is known.
    fn at(mut self, span: Range<usize>) -> Self {
        self.0.1.get_or_insert(span);
        self
    }
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0.0)
    }
}

impl std::error::Error for Problem {}

impl de::Error for Problem {
    fn custom<T: fmt::Display>(message: T) -> Self {
        Self(Box::new((message.to_string(), None)))
    }
}

/// One value and where it stands.
struct Reader<'a>(Spanned<DeValue<'a>>);

/// A number that fits one of the kinds a setting can have.
enum Number {
    Signed(i64),
    Unsigned(u64),
    Float(f64),
}

impl<'a> Reader<'a> {
    fn number(&self) -> Option<Number> {
        match self.0.get_ref() {
            DeValue::Integer(whole) => {
                let (digits, radix) = (whole.as_str(), whole.radix());
                let signed = i64::from_str_radix(digits, radix).map(Number::Signed);
                let any =
                    signed.or_else(|_| u64::from_str_radix(digits, radix).map(Number::Unsigned));
                any.ok()
            }
            DeValue::Float(written) => {
                let number: f64 = written.as_str().parse().ok()?;
                let fits = !number.is_infinite() || written.as_str().contains("inf");
                fits.then_some(Number::Float(number))
            }
            _ => None,
        }
    }

    /// The refusal of a value of another kind than `expected`.
    fn refuse(&self, expected: &dyn Expected) -> Problem {
        let large;
        let found = match self.0.get_ref() {
            DeValue::String(text) => Unexpected::Str(text),
            DeValue::Integer(whole) => match self.number() {
                Some(Number::Signed(number)) => Unexpected::Signed(number),
                Some(Number::Unsigned(number)) => Unexpected::Unsigned(number),
                _ => {
                    let (digits, radix) = (whole.as_str(), whole.radix());
                    large = if let Ok(number) = i128::from_str_radix(digits, radix) {
                        format!("integer `{number}` as i128")
                    } else if let Ok(number) = u128::from_str_radix(digits, radix) {
                        format!("integer `{number}` as u128")
                    } else {
                        return self.problem("integer number overflowed");
                    };
                    Unexpected::Other(&large)
                }
            },
            DeValue::Float(_) => match self.number() {
                Some(Number::Float(number)) => Unexpected::Float(number),
                _ => return self.problem("floating-point number overflowed"),
            },
            DeValue::Boolean(value) => Unexpected::Bool(*value),
            DeValue::Array(_) => Unexpected::Seq,
            DeValue::Table(_) | DeValue::Datetime(_) => Unexpected::Map,
        };
        Problem::invalid_type(found, expected).at(self.0.span())
    }

    fn problem(&self, message: &str) -> Problem {
        Problem::custom(message).at(self.0.span())
    }

    /// The name a value of a fixed choice has: text, or a table of one name with
    /// nothing in it. If there is something, the second part says so.
    fn choice(self) -> Result<(Spanned<String>, Option<Problem>), Problem> {
        let table = match self.0.get_ref() {
            DeValue::String(text) => {
                return Ok((Spanned::new(self.0.span(), text.to_string()), None));
            }
            DeValue::Table(table) => table,
            _ => return Err(self.problem("wanted string or table")),
        };
        let mut entries = table.iter();
        let Some((name, value)) = entries.next() else {
            return Err(self.problem("wanted exactly 1 element, found 0 elements"));
        };
        if entries.next().is_some() {
            return Err(self.problem("wanted exactly 1 element, more than 1 element"));
        }
        let filled = match value.get_ref() {
            DeValue::Array(list) if list.is_empty() => None,
            DeValue::Array(_) => Some("expected empty array".to_owned()),
            DeValue::Table(table) if table.is_empty() => None,
            DeValue::Table(_) => Some("expected empty table".to_owned()),
            other => Some(format!("expected table, found {}", other.type_str())),
        };
        let filled = filled.map(|message| Problem::custom(message).at(value.span()));
        let name = Spanned::new(name.span(), name.get_ref().to_string());
        Ok((name, filled))
    }

    /// The entries of a table. A date stands for a table of one.
    fn entries(self) -> Result<Entries<'a>, Self> {
        let span = self.0.span();
        let table = match self.0.into_inner() {
            DeValue::Table(table) => table,
            DeValue::Datetime(date) => {
                let mut table = DeTable::new();
                table.insert(
                    Spanned::new(span.clone(), DATE_KEY.into()),
                    Spanned::new(span, DeValue::String(date.to_string().into())),
                );
                table
            }
            other => return Err(Self(Spanned::new(span, other))),
        };
        Ok(Entries {
            left: table.into_iter(),
            value: None,
        })
    }
}

/// Methods for a kind of field: the one kind of value it takes, or a refusal.
macro_rules! takes {
    ($($method:ident)* => |$reader:ident, $visitor:ident| $read:expr) => {$(
        fn $method<V: Visitor<'de>>(self, $visitor: V) -> Result<V::Value, Problem> {
            let $reader = self;
            let span = $reader.0.span();
            $read.map_err(|problem: Problem| problem.at(span))
        }
    )*};
}

impl<'de> Deserializer<'de> for Reader<'de> {
    type Error = Problem;

    takes!(deserialize_any deserialize_ignored_any => |reader, visitor| match reader.0.get_ref() {
        DeValue::String(_) => reader.deserialize_string(visitor),
        DeValue::Integer(_) => reader.deserialize_i64(visitor),
        DeValue::Float(_) => reader.deserialize_f64(visitor),
        DeValue::Boolean(_) => reader.deserialize_bool(visitor),
        DeValue::Array(_) => reader.deserialize_seq(visitor),
        DeValue::Table(_) | DeValue::Datetime(_) => reader.deserialize_map(visitor),
    });

    takes!(deserialize_string deserialize_str deserialize_identifier deserialize_char
           deserialize_bytes deserialize_byte_buf => |reader, visitor| match reader.0.get_ref() {
        DeValue::String(text) => visitor.visit_str(text),
        _ => Err(reader.refuse(&visitor)),
    });

    takes!(deserialize_i8 deserialize_i16 deserialize_i32 deserialize_i64 deserialize_i128
           deserialize_u8 deserialize_u16 deserialize_u32 deserialize_u64 deserialize_u128
           => |reader, visitor| match reader.number() {
        Some(Number::Signed(number)) => visitor.visit_i64(number),
        Some(Number::Unsigned(number)) => visitor.visit_u64(number),
        _ => Err(reader.refuse(&visitor)),
    });

    takes!(deserialize_f64 deserialize_f32 => |reader, visitor| match reader.number() {
        Some(Number::Float(number)) => visitor.visit_f64(number),
        _ => reader.deserialize_i64(visitor),
    });

    takes!(deserialize_bool => |reader, visitor| match reader.0.get_ref() {
        DeValue::Boolean(value) => visitor.visit_bool(*value),
        _ => Err(reader.refuse(&visitor)),
    });

    takes!(deserialize_unit => |reader, visitor| Err(reader.refuse(&visitor)));

    // What is not written is left out of the table, so what is there is a value.
    takes!(deserialize_option => |reader, visitor| visitor.visit_some(reader));

    takes!(deserialize_seq => |reader, visitor| {
        let span = reader.0.span();
        match reader.0.into_inner() {
            DeValue::Array(list) => visitor.visit_seq(Items(list.into_iter())),
            other => Err(Reader(Spanned::new(span, other)).refuse(&visitor)),
        }
    });

    takes!(deserialize_map => |reader, visitor| match reader.entries() {
        Ok(entries) => visitor.visit_map(entries),
        Err(reader) => Err(reader.refuse(&visitor)),
    });

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Problem> {
        self.deserialize_map(visitor)
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Problem> {
        let (name, filled) = self.choice()?;
        let span = name.span();
        let name: StringDeserializer<Problem> = name.into_inner().into_deserializer();
        let read = visitor.visit_enum(name);
        let read = read.map_err(|problem| problem.at(span))?;
        filled.map_or(Ok(read), Err)
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Problem> {
        let span = self.0.span();
        visitor
            .visit_newtype_struct(self)
            .map_err(|problem| problem.at(span))
    }

    fn deserialize_unit_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Problem> {
        self.deserialize_unit(visitor)
    }

    fn deserialize_tuple<V: Visitor<'de>>(
        self,
        _len: usize,
        visitor: V,
    ) -> Result<V::Value, Problem> {
        self.deserialize_seq(visitor)
    }

    fn deserialize_tuple_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _len: usize,
        visitor: V,
    ) -> Result<V::Value, Problem> {
        self.deserialize_seq(visitor)
    }
}

/// What is left of a list.
struct Items<'a>(<DeArray<'a> as IntoIterator>::IntoIter);

impl<'de> SeqAccess<'de> for Items<'de> {
    type Error = Problem;

    fn next_element_seed<S: DeserializeSeed<'de>>(
        &mut self,
        seed: S,
    ) -> Result<Option<S::Value>, Problem> {
        self.0
            .next()
            .map(|value| seed.deserialize(Reader(value)))
            .transpose()
    }
}

/// What is left of a table, and the value of the key read last.
struct Entries<'a> {
    left: <DeTable<'a> as IntoIterator>::IntoIter,
    value: Option<Spanned<DeValue<'a>>>,
}

impl<'de> MapAccess<'de> for Entries<'de> {
    type Error = Problem;

    fn next_key_seed<S: DeserializeSeed<'de>>(
        &mut self,
        seed: S,
    ) -> Result<Option<S::Value>, Problem> {
        let Some((key, value)) = self.left.next() else {
            return Ok(None);
        };
        self.value = Some(value);
        let span = key.span();
        let key: StringDeserializer<Problem> = key.into_inner().into_owned().into_deserializer();
        seed.deserialize(key)
            .map(Some)
            .map_err(|problem| problem.at(span))
    }

    fn next_value_seed<S: DeserializeSeed<'de>>(&mut self, seed: S) -> Result<S::Value, Problem> {
        match self.value.take() {
            Some(value) => {
                let span = value.span();
                seed.deserialize(Reader(value))
                    .map_err(|problem| problem.at(span))
            }
            None => Err(Problem::custom("a value was read before its key")),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;

    use super::*;
    use crate::config::{ProjectConfig, UserConfig};

    /// Values of every kind, good and bad, for any key.
    const VALUES: &[&str] = &[
        "'text'",
        "'ask'",
        "'high'",
        "''",
        "7",
        "-7",
        "9223372036854775808",
        "18446744073709551616",
        "999999999999999999999999999999999999999999",
        "0x1f",
        "1_000",
        "1.5",
        "3.0",
        "inf",
        "nan",
        "true",
        "2026-12-25",
        "2026-12-25T01:02:03Z",
        "[]",
        "['a', \"b\"]",
        "['a', 1]",
        "[1, 2]",
        "[{ tool = 'shell', match = 'git *', decision = 'allow' }]",
        "{}",
        "{ ask = {} }",
        "{ ask = [] }",
        "{ ask = 1 }",
        "{ ask = {}, auto = {} }",
        "{ a = 'b' }",
        "{ a = { b = 1 } }",
        "{ default = 'model' }",
        "{ default = { id = 'model', context_window = 200000 } }",
        "{ default = { id = 'model', prices = { input = 1, output = 2.5 } } }",
        "{ default = { id = 7 } }",
        "{ default = { id = 'model', unknown = 1 } }",
        "{ local = { base_url = 'http://localhost:1', headers = { a = 'b' } } }",
        "{ local = { base_url = 'http://localhost:1', headers = { a = 1 } } }",
        "{ local = { compat = { a = 2026-12-25, b = [1, { c = 1.5 }], d = true } } }",
        "{ db = { command = 'x', args = ['a'], env = { A = 'b' } } }",
        "{ db = { url = 1 } }",
        "{ rules = [{ tool = 'shell', match = 'a', decision = 'maybe' }] }",
        "{ rules = [{ tool = 'shell' }] }",
        "{ name = 'n', argv = ['x'] }",
        "{ name = 'n', argv = ['x'], timeout_ms = 'soon' }",
        "{ steps = 'unlimited' }",
        "{ steps = -1 }",
    ];

    /// Reads `text` both ways and holds the results against each other.
    fn compare<T: DeserializeOwned + fmt::Debug>(text: &str) -> bool {
        let ours = from_text::<T>(text);
        // The one difference: a table given as a list of its values.
        let listed = "invalid type: sequence, expected struct";
        if matches!(&ours, Err(err) if err.message().starts_with(listed)) {
            return false;
        }
        let theirs = toml::from_str::<T>(text);
        match (&ours, &theirs) {
            (Ok(ours), Ok(theirs)) => {
                assert_eq!(format!("{ours:?}"), format!("{theirs:?}"), "{text}");
            }
            (Err(ours), Err(theirs)) => {
                assert_eq!(ours.to_string(), theirs.to_string(), "{text}");
                assert_eq!(ours.span(), theirs.span(), "{text}");
            }
            _ => panic!("{text}\nread: {ours:?}\nexpected: {theirs:?}"),
        }
        ours.is_ok()
    }

    #[test]
    fn every_setting_reads_as_the_parser_itself_reads_it() {
        let mut read = 0;
        for key in crate::config::USER_KEYS {
            for value in VALUES {
                let text = format!("# first line\n{key} = {value}\n");
                read += usize::from(compare::<UserConfig>(&text));
                compare::<ProjectConfig>(&text);
            }
        }
        assert!(read > 100, "only {read} of the values fit any key");
        compare::<UserConfig>("");
        compare::<UserConfig>("model = \n");
        compare::<UserConfig>("[permission]\nrules = 1\n");
        compare::<UserConfig>("[[hooks]]\nevent = 'stop'\nname = 'n'\nargv = ['x']\n");
        compare::<UserConfig>("[[hooks]]\nevent = 'never'\nname = 'n'\nargv = ['x']\n");
    }

    #[test]
    fn a_struct_given_as_a_list_is_refused_where_it_stands() {
        #[derive(Debug, Deserialize)]
        struct Outer {
            #[allow(dead_code)]
            inner: Inner,
        }
        #[derive(Debug, Deserialize)]
        struct Inner {
            #[allow(dead_code)]
            name: String,
        }
        let err = from_text::<Outer>("inner = ['x']\n").expect_err("refused");
        assert_eq!(
            err.message(),
            "invalid type: sequence, expected struct Inner"
        );
        assert_eq!(err.span(), Some(8..13));
    }
}
