//! Reads the report the fake harness prints when it starts: one JSON object
//! on a line of its own, which starts with `{"arguments":`.

use extensions::json::{self, Value};

/// The report's line in `output`, from its start to the end of `output`.
fn start(output: &str) -> Option<&str> {
    (output.find("{\"arguments\":")).map(|at| &output[at..])
}

/// Whether `output` holds the whole report, up to the end of its line, as a
/// terminal shows it once the harness has reported.
pub fn shown(output: &str) -> bool {
    start(output).is_some_and(|line| line.contains('\n'))
}

/// The report in `output`, which may hold more than the report, as a
/// terminal's does.
fn read(output: &str) -> Value {
    let line = start(output).unwrap_or_else(|| panic!("no report: {output:?}"));
    let line = line.lines().next().unwrap();
    json::parse(line).unwrap_or_else(|| panic!("the report isn't JSON: {output:?}"))
}

/// The value at `path` in the report, such as `["network", "resolvers"]`.
fn at(output: &str, path: &[&str]) -> Option<Value> {
    let report = read(output);
    let found = path.iter().try_fold(&report, |value, name| value.get(name));
    found.cloned()
}

/// The string at `path`, such as `["directory"]`.
pub fn string(output: &str, path: &[&str]) -> String {
    (at(output, path).as_ref().and_then(Value::as_str))
        .unwrap_or_else(|| panic!("no string {path:?}: {output:?}"))
        .to_owned()
}

/// The value the harness saw for the variable `name`.
pub fn seen(output: &str, name: &str) -> String {
    (at(output, &["environment", name])
        .as_ref()
        .and_then(Value::as_str))
    .unwrap_or_else(|| panic!("the harness didn't see {name}: {output:?}"))
    .to_owned()
}

/// The strings in the array at `path`, such as `["network", "resolvers"]`.
pub fn array(output: &str, path: &[&str]) -> Vec<String> {
    let found = at(output, path);
    let items = (found.as_ref().and_then(Value::as_array))
        .unwrap_or_else(|| panic!("no array {path:?}: {output:?}"));
    (items.iter())
        .map(|item| item.as_str().expect("a string").to_owned())
        .collect()
}

/// The conversation history the harness found: each file's path below where
/// the harness keeps it, and what it holds.
pub fn sessions(output: &str) -> Vec<(String, String)> {
    let found = at(output, &["sessions"]);
    let found = (found.as_ref().and_then(Value::as_object))
        .unwrap_or_else(|| panic!("no sessions: {output:?}"));
    (found.iter())
        .map(|(path, held)| (path.clone(), held.as_str().expect("a string").to_owned()))
        .collect()
}
