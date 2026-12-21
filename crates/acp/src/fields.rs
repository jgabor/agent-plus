//! Reads the members of a JSON object strictly, and builds the members of
//! one to write.
//!
//! A member that is absent or `null` is missing, because ACP writes an
//! optional member either way. A member of the wrong type is refused, and a
//! member that no reader asks for is ignored, so a newer minor version of ACP
//! reads.

use extensions::json::Value;

/// Why a message's members aren't what its method takes, naming the member.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Invalid(pub String);

/// The members of one JSON object, with the path that names it in an error.
#[derive(Clone)]
pub(crate) struct Object<'a> {
    members: &'a [(String, Value)],
    path: String,
}

impl<'a> Object<'a> {
    /// `value` as an object, which `path` names.
    pub(crate) fn new(value: &'a Value, path: &str) -> Result<Self, Invalid> {
        match value {
            Value::Object(members) => Ok(Object {
                members,
                path: path.to_string(),
            }),
            _ => Err(Invalid(format!("{path} is not an object"))),
        }
    }

    /// The path of the member `name`.
    pub(crate) fn path(&self, name: &str) -> String {
        match self.path.as_str() {
            "" => name.to_string(),
            path => format!("{path}.{name}"),
        }
    }

    /// The member `name`, unless it is absent or `null`.
    pub(crate) fn get(&self, name: &str) -> Option<&'a Value> {
        let (_, value) = self.members.iter().find(|(key, _)| key == name)?;
        (*value != Value::Null).then_some(value)
    }

    /// Whether the object has a member named `name`, even if its value is `null`.
    pub(crate) fn has(&self, name: &str) -> bool {
        self.members.iter().any(|(key, _)| key == name)
    }

    fn missing(&self, name: &str) -> Invalid {
        Invalid(format!("{} is missing", self.path(name)))
    }

    fn wrong(&self, name: &str, kind: &str) -> Invalid {
        Invalid(format!("{} is not {kind}", self.path(name)))
    }

    pub(crate) fn string(&self, name: &str) -> Result<String, Invalid> {
        self.optional_string(name)?
            .ok_or_else(|| self.missing(name))
    }

    pub(crate) fn optional_string(&self, name: &str) -> Result<Option<String>, Invalid> {
        match self.get(name) {
            None => Ok(None),
            Some(Value::String(text)) => Ok(Some(text.clone())),
            Some(_) => Err(self.wrong(name, "a string")),
        }
    }

    pub(crate) fn bool(&self, name: &str) -> Result<bool, Invalid> {
        self.optional_bool(name)?.ok_or_else(|| self.missing(name))
    }

    pub(crate) fn optional_bool(&self, name: &str) -> Result<Option<bool>, Invalid> {
        match self.get(name) {
            None => Ok(None),
            Some(Value::Bool(value)) => Ok(Some(*value)),
            Some(_) => Err(self.wrong(name, "true or false")),
        }
    }

    /// A whole number from `min` to `max`, written with no fraction and no
    /// exponent.
    pub(crate) fn optional_integer(
        &self,
        name: &str,
        min: i64,
        max: i64,
    ) -> Result<Option<i64>, Invalid> {
        match self.get(name) {
            None => Ok(None),
            Some(value) => integer(value)
                .filter(|number| (min..=max).contains(number))
                .map(Some)
                .ok_or_else(|| self.wrong(name, &format!("a whole number from {min} to {max}"))),
        }
    }

    pub(crate) fn integer(&self, name: &str, min: i64, max: i64) -> Result<i64, Invalid> {
        self.optional_integer(name, min, max)?
            .ok_or_else(|| self.missing(name))
    }

    /// A whole number from `0` to `u64::MAX`, written with no sign, fraction,
    /// or exponent.
    pub(crate) fn optional_u64(&self, name: &str) -> Result<Option<u64>, Invalid> {
        match self.get(name) {
            None => Ok(None),
            Some(value) => uint(value)
                .map(Some)
                .ok_or_else(|| self.wrong(name, "a non-negative whole number")),
        }
    }

    pub(crate) fn u64(&self, name: &str) -> Result<u64, Invalid> {
        self.optional_u64(name)?.ok_or_else(|| self.missing(name))
    }

    /// A finite JSON number as `f64`.
    pub(crate) fn float(&self, name: &str) -> Result<f64, Invalid> {
        match self.get(name) {
            None => Err(self.missing(name)),
            Some(value) => float(value).ok_or_else(|| self.wrong(name, "a finite number")),
        }
    }

    pub(crate) fn object(&self, name: &str) -> Result<Object<'a>, Invalid> {
        self.optional_object(name)?
            .ok_or_else(|| self.missing(name))
    }

    pub(crate) fn optional_object(&self, name: &str) -> Result<Option<Object<'a>>, Invalid> {
        match self.get(name) {
            None => Ok(None),
            Some(Value::Object(members)) => Ok(Some(Object {
                members,
                path: self.path(name),
            })),
            Some(_) => Err(self.wrong(name, "an object")),
        }
    }

    pub(crate) fn optional_array(&self, name: &str) -> Result<Option<&'a [Value]>, Invalid> {
        match self.get(name) {
            None => Ok(None),
            Some(Value::Array(values)) => Ok(Some(values)),
            Some(_) => Err(self.wrong(name, "an array")),
        }
    }

    /// The array `name` of strings, or an empty one if it is missing.
    pub(crate) fn strings(&self, name: &str) -> Result<Vec<String>, Invalid> {
        let values = self.optional_array(name)?.unwrap_or_default();
        values
            .iter()
            .map(|value| value.as_str().map(str::to_string))
            .collect::<Option<_>>()
            .ok_or_else(|| self.wrong(name, "an array of strings"))
    }

    /// Each item of the array `name`, read by `read` with its path.
    pub(crate) fn each<T>(
        &self,
        name: &str,
        read: impl Fn(&Value, &str) -> Result<T, Invalid>,
    ) -> Result<Vec<T>, Invalid> {
        self.optional_each(name, read)?
            .ok_or_else(|| self.missing(name))
    }

    pub(crate) fn optional_each<T>(
        &self,
        name: &str,
        read: impl Fn(&Value, &str) -> Result<T, Invalid>,
    ) -> Result<Option<Vec<T>>, Invalid> {
        let Some(values) = self.optional_array(name)? else {
            return Ok(None);
        };
        let path = self.path(name);
        (values.iter().enumerate())
            .map(|(at, value)| read(value, &format!("{path}[{at}]")))
            .collect::<Result<_, _>>()
            .map(Some)
    }

    /// The member `name` as a name that `from_name` knows.
    pub(crate) fn optional_name<T>(
        &self,
        name: &str,
        from_name: fn(&str) -> Option<T>,
    ) -> Result<Option<T>, Invalid> {
        match self.optional_string(name)? {
            None => Ok(None),
            Some(text) => from_name(&text)
                .map(Some)
                .ok_or_else(|| Invalid(format!("{} can't be {text:?}", self.path(name)))),
        }
    }

    pub(crate) fn name<T>(
        &self,
        name: &str,
        from_name: fn(&str) -> Option<T>,
    ) -> Result<T, Invalid> {
        self.optional_name(name, from_name)?
            .ok_or_else(|| self.missing(name))
    }
}

/// A JSON number that is a whole number, written as one: `i64`'s parser
/// refuses a fraction and an exponent.
pub fn integer(value: &Value) -> Option<i64> {
    match value {
        Value::Number(text) => text.parse().ok(),
        _ => None,
    }
}

/// A JSON number that is a whole number from `0` to `u64::MAX`, written with
/// no sign, fraction, or exponent.
pub fn uint(value: &Value) -> Option<u64> {
    match value {
        Value::Number(text) if text.bytes().all(|b| b.is_ascii_digit()) => text.parse().ok(),
        _ => None,
    }
}

/// A JSON number that fits in a finite `f64`.
pub fn float(value: &Value) -> Option<f64> {
    match value {
        Value::Number(text) if !text.starts_with('+') => {
            text.parse::<f64>().ok().filter(|number| number.is_finite())
        }
        _ => None,
    }
}

/// Builds the members of an object in order, leaving out each one that is
/// `None`.
#[derive(Default)]
pub(crate) struct Members(Vec<(String, Value)>);

impl Members {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn with(mut self, name: &str, value: impl Into<Value>) -> Self {
        self.0.push((name.to_string(), value.into()));
        self
    }

    pub(crate) fn maybe(self, name: &str, value: Option<impl Into<Value>>) -> Self {
        match value {
            Some(value) => self.with(name, value),
            None => self,
        }
    }

    pub(crate) fn extend(mut self, more: Members) -> Self {
        self.0.extend(more.0);
        self
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn into_vec(self) -> Vec<(String, Value)> {
        self.0
    }
}

impl From<Members> for Value {
    fn from(members: Members) -> Value {
        Value::Object(members.0)
    }
}

pub(crate) fn string(text: &str) -> Value {
    Value::String(text.to_string())
}

pub(crate) fn number(number: i64) -> Value {
    Value::Number(number.to_string())
}

pub(crate) fn unsigned(number: u64) -> Value {
    Value::Number(number.to_string())
}

pub(crate) fn finite_number(number: f64) -> Option<Value> {
    if !number.is_finite() {
        return None;
    }
    let number = if number == 0.0 { 0.0 } else { number };
    Some(Value::Number(number.to_string()))
}

pub(crate) fn strings(texts: &[String]) -> Value {
    Value::Array(texts.iter().map(|text| string(text)).collect())
}
