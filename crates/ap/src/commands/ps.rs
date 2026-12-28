//! `ap ps`, from SPEC.md's `ap ps` section. It reads the store's runtime
//! directory, where [`ap::runs::bind`] puts each run's socket or a link to
//! it, and lists each run there whose `ap run` still holds the lock on its
//! record: a header row, then a row per run, newest first, with its name, its
//! agent, and when it started, in UTC.
//!
//! `ap ps -a` reads the store's runs instead, and lists each one that is
//! active or has a log, with its status. It names each run whose record it
//! can't read in full on standard error.
//!
//! When a run it lists is active and forwards ports, a last column shows
//! each, as its record keeps them. When another agent called a run it lists,
//! a column before the ports shows the run that called each run: the last in
//! its record's chain, or `-` for a run that no agent called.

use std::cmp::Ordering;
use std::ffi::OsString;
use std::io;
use std::path::Path;

use ap::output;
use store::{Run, Runs};

/// Reads `ap ps`'s arguments: none, or `-a`.
pub fn parse(args: &[OsString]) -> Option<bool> {
    match args {
        [] => Some(false),
        [all] if all == "-a" => Some(true),
        _ => None,
    }
}

/// Lists the active runs, and returns the exit status.
pub fn run(all: bool) -> u8 {
    let home = std::env::var_os("HOME");
    let Some(root) = ap::store::default_root(
        std::env::var_os("XDG_DATA_HOME").as_deref(),
        home.as_deref(),
    ) else {
        output::eprintln("ap: HOME isn't an absolute path, so there's no place for the store");
        return 1;
    };
    let listed = match all {
        true => kept(&Runs::new(&root)).map(|(rows, warnings)| {
            for warning in warnings {
                output::eprintln(format_args!("ap: {}", ap::store::warning(warning)));
            }
            rows
        }),
        false => active(&root).map(|runs| {
            runs.into_iter()
                .map(|run| Row { run, status: None })
                .collect()
        }),
    };
    let printed = listed
        .map_err(|error| error.to_string())
        .and_then(|rows| output::write(table(rows, all)));
    match printed {
        Ok(()) => 0,
        Err(error) => {
            output::eprintln(format_args!("ap: {error}"));
            1
        }
    }
}

/// The runs in the store at `root` that are active and have a socket, each
/// with the ports it forwards.
pub(super) fn active(root: &Path) -> io::Result<Vec<Run>> {
    let runs = Runs::new(root);
    let dir = ap::runs::found_dir(root);
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(io::Error::new(
                error.kind(),
                format!("{}: {error}", dir.display()),
            ));
        }
    };
    let mut active = Vec::new();
    for entry in entries {
        let file = entry?.file_name();
        let Some(name) = file
            .to_str()
            .and_then(|file| file.strip_suffix(".sock"))
            .filter(|name| store::valid_run_name(name))
        else {
            continue;
        };
        // A run can end between the two reads.
        if runs.active(name)?
            && let Some(run) = runs.get(name)?
        {
            active.push(run);
        }
    }
    Ok(active)
}

/// A run to list, and its status if `ap ps -a` lists it.
struct Row {
    run: Run,
    status: Option<String>,
}

/// The runs that are active or have a log, with their status: `running`, or
/// `exited` and the status its `ap run` recorded, or `?` if there is none,
/// because its `ap run` hasn't recorded it yet, or was killed. Only an
/// active run keeps its ports. A warning for each record that can't be read
/// in full comes with them, in the order of the runs' names.
fn kept(runs: &Runs) -> io::Result<(Vec<Row>, Vec<String>)> {
    let listed = runs.list()?;
    let mut warnings: Vec<(String, String)> = (listed.unreadable.into_iter())
        .map(|record| (record.name, record.error))
        .collect();
    let mut kept = Vec::new();
    for mut run in listed.runs {
        if let Some(damage) = &run.damage {
            warnings.push((run.name.clone(), format!("run {}: {damage}", run.name)));
        }
        let status = if runs.active(&run.name)? {
            "running".to_owned()
        } else if runs.log(&run.name)?.is_some() {
            // The run may have ended since it was read, and its status been
            // recorded since.
            let exited = runs.get(&run.name)?.and_then(|run| run.exited);
            let exited = exited.map_or("?".to_owned(), |status| status.to_string());
            // A finished run forwards nothing.
            run.ports.clear();
            format!("exited {exited}")
        } else {
            continue;
        };
        kept.push(Row {
            run,
            status: Some(status),
        });
    }
    warnings.sort_unstable();
    let warnings = warnings.into_iter().map(|(_, warning)| warning).collect();
    Ok((kept, warnings))
}

/// The header and a row per run, newest first, in aligned columns, with a
/// column for the status with `all`, one for the caller when another agent
/// called a run, and one for the ports when a run forwards any.
fn table(mut runs: Vec<Row>, all: bool) -> String {
    runs.sort_by(|a, b| newest_first(&a.run, &b.run));
    let called = runs.iter().any(|row| !row.run.chain.is_empty());
    let ports = runs.iter().any(|row| !row.run.ports.is_empty());
    let mut header = vec!["NAME", "AGENT", "STARTED"];
    header.extend(all.then_some("STATUS"));
    header.extend(called.then_some("CALLER"));
    header.extend(ports.then_some("PORTS"));
    let mut rows = vec![header.into_iter().map(str::to_owned).collect::<Vec<_>>()];
    rows.extend(runs.into_iter().map(|row| {
        let run = row.run;
        let mut cells = vec![run.name, run.agent, utc(run.started)];
        cells.extend(all.then(|| row.status.unwrap_or_default()));
        cells.extend(called.then(|| run.chain.last().map_or("-", String::as_str).to_owned()));
        cells.extend(ports.then(|| {
            (run.ports.iter())
                .map(|port| format!("127.0.0.1:{}->{}", port.host, port.guest))
                .collect::<Vec<_>>()
                .join(", ")
        }));
        cells
    }));
    // A time is 20 characters wide, which the header keeps without a run.
    let mut widths = vec![0, 0, utc(0).len()];
    widths.resize(rows[0].len(), 0);
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.len());
        }
    }
    rows.iter()
        .map(|row| {
            let (last, padded) = row.split_last().expect("a row has cells");
            let mut line: String = (padded.iter().zip(&widths))
                .map(|(cell, width)| format!("{cell:width$}  "))
                .collect();
            line.push_str(last);
            line.truncate(line.trim_end().len());
            line + "\n"
        })
        .collect()
}

/// The order that `ap ps` lists runs in: newest first, and then by name.
pub(super) fn newest_first(a: &Run, b: &Run) -> Ordering {
    (b.started.cmp(&a.started)).then_with(|| a.name.cmp(&b.name))
}

/// A time in nanoseconds since the Unix epoch, to the second, in UTC.
pub(super) fn utc(nanoseconds: u128) -> String {
    let seconds = (nanoseconds / 1_000_000_000) as u64;
    let (days, time) = (seconds / 86_400, seconds % 86_400);
    // Howard Hinnant's `civil_from_days`, for days since 1970-01-01.
    let shifted = days + 719_468;
    let era = shifted / 146_097;
    let day_of_era = shifted % 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        time / 3600,
        time / 60 % 60,
        time % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(name: &str, agent: &str, started: u128) -> Row {
        Row {
            run: Run {
                name: name.to_owned(),
                agent: agent.to_owned(),
                started,
                exited: None,
                ports: Vec::new(),
                chain: Vec::new(),
                damage: None,
            },
            status: None,
        }
    }

    #[test]
    fn a_time_prints_in_utc_to_the_second() {
        assert_eq!(utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(utc(951_782_400_999_999_999), "2000-02-29T00:00:00Z");
        assert_eq!(utc(1_794_567_729_123_456_789), "2026-11-13T11:02:09Z");
        assert_eq!(utc(4_107_542_399_000_000_000), "2100-02-28T23:59:59Z");
    }

    #[test]
    fn rows_are_newest_first_under_aligned_headers() {
        let second = 1_000_000_000;
        let table = table(
            vec![
                run("k3x9q2mf", "notes", 10 * second),
                run("a0b1c2d3", "my-long-agent", 30 * second),
                run("zz9", "x", 20 * second),
            ],
            false,
        );
        assert_eq!(
            table,
            "NAME      AGENT          STARTED\n\
             a0b1c2d3  my-long-agent  1970-01-01T00:00:30Z\n\
             zz9       x              1970-01-01T00:00:20Z\n\
             k3x9q2mf  notes          1970-01-01T00:00:10Z\n"
        );
        assert_eq!(table_header(), "NAME  AGENT  STARTED\n");
    }

    fn table_header() -> String {
        table(Vec::new(), false)
    }

    #[test]
    fn with_all_a_column_shows_each_status() {
        let second = 1_000_000_000;
        let mut running = run("k3x9q2mf", "notes", 10 * second);
        running.status = Some("running".to_owned());
        let mut exited = run("a0b1c2d3", "x", 30 * second);
        exited.status = Some("exited 137".to_owned());
        assert_eq!(
            table(vec![running, exited], true),
            "NAME      AGENT  STARTED               STATUS\n\
             a0b1c2d3  x      1970-01-01T00:00:30Z  exited 137\n\
             k3x9q2mf  notes  1970-01-01T00:00:10Z  running\n"
        );
        assert_eq!(
            table(Vec::new(), true),
            "NAME  AGENT  STARTED               STATUS\n"
        );
    }

    #[test]
    fn a_last_column_shows_the_ports_only_when_a_run_forwards_one() {
        let second = 1_000_000_000;
        let rows = || {
            let mut forwarding = run("k3x9q2mf", "notes", 10 * second);
            let forward = |host, guest| store::Forward { host, guest };
            forwarding.run.ports = vec![forward(5174, 5173), forward(9000, 8080)];
            vec![forwarding, run("a0b1c2d3", "x", 30 * second)]
        };
        assert_eq!(
            table(rows(), false),
            "NAME      AGENT  STARTED               PORTS\n\
             a0b1c2d3  x      1970-01-01T00:00:30Z\n\
             k3x9q2mf  notes  1970-01-01T00:00:10Z  127.0.0.1:5174->5173, 127.0.0.1:9000->8080\n"
        );
        let mut rows = rows();
        rows[0].status = Some("running".to_owned());
        rows[1].status = Some("exited 0".to_owned());
        assert_eq!(
            table(rows, true),
            "NAME      AGENT  STARTED               STATUS    PORTS\n\
             a0b1c2d3  x      1970-01-01T00:00:30Z  exited 0\n\
             k3x9q2mf  notes  1970-01-01T00:00:10Z  running   127.0.0.1:5174->5173, 127.0.0.1:9000->8080\n"
        );
    }
}
