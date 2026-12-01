//! Reads the report the fake harness prints when it starts: one JSON object
//! on a line of its own, which starts with `{"arguments":`.

use extensions::json::{self, Value};

/// The report in `output`, which may hold more than the report, as a
/// terminal's does.
fn read(output: &str) -> Value {
    let at = (output.find("{\"arguments\":")).unwrap_or_else(|| panic!("no report: {output:?}"));
    let line = output[at..].lines().next().unwrap();
    json::parse(line).unwrap_or_else(|| panic!("the report isn't JSON: {output:?}"))
}

/// The value the harness saw for the variable `name`.
pub fn seen(output: &str, name: &str) -> String {
    let report = read(output);
    let value = report.get("environment").and_then(|all| all.get(name));
    (value.and_then(Value::as_str))
        .unwrap_or_else(|| panic!("the harness didn't see {name}: {output:?}"))
        .to_owned()
}

/// The strings in the array at `path`, such as `["network", "resolvers"]`.
pub fn array(output: &str, path: &[&str]) -> Vec<String> {
    let report = read(output);
    let found = path.iter().try_fold(&report, |value, name| value.get(name));
    let items = (found.and_then(Value::as_array))
        .unwrap_or_else(|| panic!("no array {path:?}: {output:?}"));
    (items.iter())
        .map(|item| item.as_str().expect("a string").to_owned())
        .collect()
}

/// The conversation history the harness found: each file's path below where
/// the harness keeps it, and what it holds.
pub fn sessions(output: &str) -> Vec<(String, String)> {
    let report = read(output);
    let found = (report.get("sessions").and_then(Value::as_object))
        .unwrap_or_else(|| panic!("no sessions: {output:?}"));
    (found.iter())
        .map(|(path, held)| (path.clone(), held.as_str().expect("a string").to_owned()))
        .collect()
}
