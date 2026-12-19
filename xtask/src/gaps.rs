//! `cargo xtask gaps`: what stands between the scores and the goal, in the
//! order the planner should take it.

use crate::json::quoted;
use crate::ledger::Program;
use crate::{
    Problem, Verdict, accepts, bench, journey, ledger, lock, roadmap, score, testrun, workspace,
};
use std::collections::BTreeMap;
use std::env;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Enables per-phase timing lines on stderr when set to anything other than
/// empty, `0`, or `false` (case-insensitive).
const TIMING_VAR: &str = "XTASK_GAPS_TIMING";
/// How many slowest test programs to print when timing is enabled.
const SLOWEST_PROGRAMS: usize = 10;

/// Whether `value` turns phase timing on.
fn timing_enabled(value: Option<&OsStr>) -> bool {
    let Some(value) = value else {
        return false;
    };
    match value.to_str() {
        Some(text) => {
            let trimmed = text.trim();
            !trimmed.is_empty() && trimmed != "0" && !trimmed.eq_ignore_ascii_case("false")
        }
        None => !value.is_empty(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WaitKind {
    Place,
    ActivityLock,
}

/// Tracks cumulative lock wait durations heard from `lock::watch`.
#[derive(Default)]
struct WaitState {
    active: Option<(WaitKind, Instant)>,
    place: Duration,
    activity_lock: Duration,
}

impl WaitState {
    fn credit(&mut self, kind: WaitKind, elapsed: Duration) {
        match kind {
            WaitKind::Place => self.place += elapsed,
            WaitKind::ActivityLock => self.activity_lock += elapsed,
        }
    }

    fn on_event(&mut self, wait: Option<lock::Wait>, now: Instant) {
        if let Some((kind, started)) = self.active.take() {
            self.credit(kind, now.saturating_duration_since(started));
        }
        if let Some(wait) = wait {
            let kind = match wait {
                // Waiting on the target directory is part of waiting for a place.
                lock::Wait::Target | lock::Wait::Place => WaitKind::Place,
                lock::Wait::Activity => WaitKind::ActivityLock,
            };
            self.active = Some((kind, now));
        }
    }

    fn totals(&mut self, now: Instant) -> (Duration, Duration) {
        if let Some((kind, started)) = self.active {
            self.credit(kind, now.saturating_duration_since(started));
            self.active = Some((kind, now));
        }
        (self.place, self.activity_lock)
    }
}

fn wait_delta(before: (Duration, Duration), after: (Duration, Duration)) -> Duration {
    after.0.saturating_sub(before.0) + after.1.saturating_sub(before.1)
}

fn snapshot_waits(waits: &Option<Arc<Mutex<WaitState>>>) -> (Duration, Duration) {
    match waits {
        Some(waits) => waits
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .totals(Instant::now()),
        None => (Duration::ZERO, Duration::ZERO),
    }
}

struct Timings {
    github: Duration,
    place_wait: Duration,
    activity_lock_wait: Duration,
    tests: Duration,
    programs: Vec<Program>,
    scoring: Duration,
    journey: Duration,
    journey_steps: Vec<(i64, &'static str, f64)>,
    ledger: Duration,
    total: Duration,
}

impl Timings {
    fn format(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "gaps timing: github {:.3}s", self.github.as_secs_f64());
        let _ = writeln!(
            out,
            "gaps timing: place_wait {:.3}s",
            self.place_wait.as_secs_f64()
        );
        let _ = writeln!(
            out,
            "gaps timing: activity_lock_wait {:.3}s",
            self.activity_lock_wait.as_secs_f64()
        );

        let mut by_package: BTreeMap<&str, (usize, f64)> = BTreeMap::new();
        let mut program_sum = 0.0;
        for program in &self.programs {
            program_sum += program.seconds;
            let entry = by_package.entry(&program.package).or_insert((0, 0.0));
            entry.0 += 1;
            entry.1 += program.seconds;
        }
        let mut packages: Vec<(&str, usize, f64)> = by_package
            .into_iter()
            .map(|(package, (count, seconds))| (package, count, seconds))
            .collect();
        packages.sort_by(|a, b| b.2.total_cmp(&a.2).then_with(|| a.0.cmp(b.0)));

        let _ = writeln!(
            out,
            "gaps timing: tests {:.3}s (packages {}, programs {}, program_sum {:.3}s)",
            self.tests.as_secs_f64(),
            packages.len(),
            self.programs.len(),
            program_sum
        );
        for (package, count, seconds) in packages {
            let word = if count == 1 { "program" } else { "programs" };
            let _ = writeln!(
                out,
                "gaps timing: test_package {package} {seconds:.3}s ({count} {word})"
            );
        }

        let mut slowest: Vec<&Program> = self.programs.iter().collect();
        slowest.sort_by(|a, b| {
            b.seconds
                .total_cmp(&a.seconds)
                .then_with(|| a.package.cmp(&b.package))
                .then_with(|| a.name.cmp(&b.name))
        });
        for program in slowest.into_iter().take(SLOWEST_PROGRAMS) {
            let _ = writeln!(
                out,
                "gaps timing: test_program {} {} {:.3}s",
                program.package, program.name, program.seconds
            );
        }

        let _ = writeln!(
            out,
            "gaps timing: scoring {:.3}s",
            self.scoring.as_secs_f64()
        );

        let steps_sum: f64 = self.journey_steps.iter().map(|(_, _, s)| *s).sum();
        let journey_setup = (self.journey.as_secs_f64() - steps_sum).max(0.0);
        let _ = writeln!(
            out,
            "gaps timing: journey {:.3}s",
            self.journey.as_secs_f64()
        );
        let _ = writeln!(out, "gaps timing: journey_setup {journey_setup:.3}s");
        for (id, state, seconds) in &self.journey_steps {
            let _ = writeln!(out, "gaps timing: journey_step {id} {state} {seconds:.3}s");
        }

        let _ = writeln!(out, "gaps timing: ledger {:.3}s", self.ledger.as_secs_f64());
        let _ = writeln!(out, "gaps timing: total {:.3}s", self.total.as_secs_f64());
        out
    }
}

/// A gap isn't a failure of this command. A broken spec quote is, as in
/// `score`, because the list can't be trusted while one exists. So is a
/// promise that only a `t2` check proves.
pub fn run(json: bool) -> Result<Verdict, Problem> {
    let total_start = Instant::now();
    let timing = timing_enabled(env::var_os(TIMING_VAR).as_deref());
    let waits = if timing {
        let state = Arc::new(Mutex::new(WaitState::default()));
        let watcher = Arc::clone(&state);
        lock::watch(Box::new(move |wait| {
            watcher
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .on_event(wait, Instant::now());
        }));
        Some(state)
    } else {
        None
    };

    let root = workspace::root()?;
    // `gaps` runs no step that spends, nor one that needs such a step, so the
    // nightly job's last run says whether one passes. Only then does `gaps`
    // need GitHub, and it asks first, so a run that can't reach it stops early.
    let github_start = Instant::now();
    let details = match journey::left_out(&root)? {
        0 => String::new(),
        _ => roadmap::last_details(&root)?,
    };
    let github = github_start.elapsed();

    let mut hold = lock::testing(&root)?;

    let before_tests = snapshot_waits(&waits);
    let tests_start = Instant::now();
    let results = testrun::run(&root, &mut hold)?;
    let tests_wall = tests_start.elapsed();
    let after_tests = snapshot_waits(&waits);
    let tests = tests_wall.saturating_sub(wait_delta(before_tests, after_tests));
    let programs = if timing {
        testrun::slowest(usize::MAX)
    } else {
        Vec::new()
    };

    let scoring_start = Instant::now();
    let score = score::compute(&root, &results)?;
    score::report_findings(&score);
    let verdict = if score.findings.is_empty() {
        Verdict::Pass
    } else {
        Verdict::Fail
    };
    let scoring = scoring_start.elapsed();

    let before_journey = snapshot_waits(&waits);
    let journey_start = Instant::now();
    let outcomes = journey::outcomes(&root, &journey::Keys::new())?;
    let journey_wall = journey_start.elapsed();
    drop(hold);
    let after_journey = snapshot_waits(&waits);
    let (place_wait, activity_lock_wait) = after_journey;
    let journey = journey_wall.saturating_sub(wait_delta(before_journey, after_journey));
    let walked_steps = if timing {
        journey::walked().map_or_else(Vec::new, |(steps, _)| steps)
    } else {
        Vec::new()
    };

    let ledger_start = Instant::now();
    let values = ledger::at_head(&root)?.map_or_else(BTreeMap::new, |record| record.budgets);
    let budgets = bench::read_budgets(&root)?;
    let ledger = ledger_start.elapsed();

    let passed =
        |o: &journey::Outcome| o.state == "pass" || (o.spends && roadmap::passed_in(&details, o));
    let steps: Vec<_> = outcomes.iter().filter(|o| !passed(o)).collect();
    // The planner works on one milestone at a time: the first in roadmap
    // order that has a step still to pass.
    let milestone = journey::milestones(&root)?
        .into_iter()
        .map(|milestone| milestone.name)
        .find(|name| steps.iter().any(|step| step.milestone == *name));
    let missed = accepts::missed(&budgets, &values);
    if json {
        let steps: Vec<String> = steps
            .iter()
            .map(|step| {
                format!(
                    "{{\"id\":{},\"name\":{},\"milestone\":{},\"state\":{}}}",
                    step.id,
                    quoted(&step.name),
                    quoted(&step.milestone),
                    quoted(step.state)
                )
            })
            .collect();
        let missed: Vec<String> = missed
            .iter()
            .map(|budget| {
                format!(
                    "{{\"key\":{},\"name\":{},\"target\":{},\"value\":{}}}",
                    quoted(budget.key),
                    quoted(budget.name),
                    budget.target,
                    budget
                        .value
                        .map_or("null".to_string(), |value| value.to_string())
                )
            })
            .collect();
        let promises: Vec<String> = score
            .unproven
            .iter()
            .map(|(heading, sentence)| {
                format!(
                    "{{\"heading\":{},\"sentence\":{}}}",
                    quoted(heading),
                    quoted(sentence)
                )
            })
            .collect();
        println!(
            "{{\"milestone\":{},\"steps\":[{}],\"budgets\":[{}],\"promises\":[{}]}}",
            milestone.map_or("null".to_string(), |name| quoted(&name)),
            steps.join(","),
            missed.join(","),
            promises.join(",")
        );
    } else {
        if let Some(name) = milestone {
            println!("milestone {name}");
        }
        for step in steps {
            println!(
                "step {} {} {}: {}",
                step.id, step.state, step.milestone, step.name
            );
        }
        for budget in missed {
            let value = budget
                .value
                .map_or("none".to_string(), |value| value.to_string());
            println!(
                "budget {} {value} of {} {}",
                budget.key, budget.target, budget.name
            );
        }
        for (heading, sentence) in &score.unproven {
            println!("promise {heading}: {sentence}");
        }
    }

    if timing {
        let states: BTreeMap<i64, &'static str> =
            outcomes.iter().map(|o| (o.id, o.state)).collect();
        let journey_steps = walked_steps
            .into_iter()
            .map(|(id, seconds)| (id, states.get(&id).copied().unwrap_or("unknown"), seconds))
            .collect();
        let timings = Timings {
            github,
            place_wait,
            activity_lock_wait,
            tests,
            programs,
            scoring,
            journey,
            journey_steps,
            ledger,
            total: total_start.elapsed(),
        };
        eprint!("{}", timings.format());
    }

    Ok(verdict)
}

#[cfg(test)]
mod tests {
    use super::{SLOWEST_PROGRAMS, Timings, WaitState, timing_enabled};
    use crate::ledger::Program;
    use crate::lock::Wait;
    use std::ffi::OsStr;
    use std::time::{Duration, Instant};

    #[test]
    fn timing_env_var_recognizes_enabled_and_disabled_values() {
        for off in [
            None,
            Some(""),
            Some("   "),
            Some("0"),
            Some("false"),
            Some("FALSE"),
        ] {
            assert!(!timing_enabled(off.map(OsStr::new)), "{off:?}");
        }
        for on in ["1", "true", "yes", " 1 "] {
            assert!(timing_enabled(Some(OsStr::new(on))), "{on:?}");
        }
    }

    #[test]
    fn wait_state_tracks_place_target_and_activity_lock_waits() {
        let start = Instant::now();
        let mut state = WaitState::default();
        assert_eq!(state.totals(start), (Duration::ZERO, Duration::ZERO));

        state.on_event(Some(Wait::Target), start + Duration::from_millis(10));
        state.on_event(Some(Wait::Place), start + Duration::from_millis(35));
        state.on_event(None, start + Duration::from_millis(85));
        state.on_event(Some(Wait::Activity), start + Duration::from_millis(100));
        assert_eq!(
            state.totals(start + Duration::from_millis(160)),
            (Duration::from_millis(75), Duration::from_millis(60))
        );
        state.on_event(None, start + Duration::from_millis(200));
        assert_eq!(
            state.totals(start + Duration::from_millis(250)),
            (Duration::from_millis(75), Duration::from_millis(100))
        );
    }

    #[test]
    fn timings_format_reports_phases_clamps_setup_and_caps_slowest_programs() {
        let mut programs: Vec<Program> = (0..12)
            .map(|i| Program {
                package: if i % 2 == 0 { "alpha" } else { "beta" }.to_string(),
                name: format!("tests/p{i:02}.rs"),
                seconds: f64::from(i) * 0.5,
                tests: None,
            })
            .collect();
        programs.push(Program {
            package: "gamma".to_string(),
            name: "unittests src/lib.rs".to_string(),
            seconds: 10.0,
            tests: None,
        });

        let timings = Timings {
            github: Duration::from_millis(125),
            place_wait: Duration::from_millis(250),
            activity_lock_wait: Duration::from_millis(50),
            tests: Duration::from_millis(5200),
            programs,
            scoring: Duration::from_millis(42),
            journey: Duration::from_millis(1000),
            // Sum of steps exceeds journey wall slightly: setup clamps to 0.000s.
            journey_steps: vec![(1, "pass", 0.6), (2, "fail", 0.5)],
            ledger: Duration::from_millis(17),
            total: Duration::from_millis(6700),
        };
        let rendered = timings.format();
        let lines: Vec<&str> = rendered.lines().collect();

        assert!(lines.contains(&"gaps timing: github 0.125s"), "{rendered}");
        assert!(
            lines.contains(&"gaps timing: place_wait 0.250s"),
            "{rendered}"
        );
        assert!(
            lines.contains(&"gaps timing: activity_lock_wait 0.050s"),
            "{rendered}"
        );
        assert!(
            lines.contains(
                &"gaps timing: tests 5.200s (packages 3, programs 13, program_sum 43.000s)"
            ),
            "{rendered}"
        );
        assert!(
            lines.contains(&"gaps timing: test_package beta 18.000s (6 programs)"),
            "{rendered}"
        );
        assert!(
            lines.contains(&"gaps timing: test_package alpha 15.000s (6 programs)"),
            "{rendered}"
        );
        assert!(
            lines.contains(&"gaps timing: test_package gamma 10.000s (1 program)"),
            "{rendered}"
        );
        let program_lines: Vec<&&str> = lines
            .iter()
            .filter(|line| line.starts_with("gaps timing: test_program "))
            .collect();
        assert_eq!(program_lines.len(), SLOWEST_PROGRAMS, "{rendered}");
        assert_eq!(
            *program_lines[0],
            "gaps timing: test_program gamma unittests src/lib.rs 10.000s"
        );
        assert!(lines.contains(&"gaps timing: scoring 0.042s"), "{rendered}");
        assert!(lines.contains(&"gaps timing: journey 1.000s"), "{rendered}");
        assert!(
            lines.contains(&"gaps timing: journey_setup 0.000s"),
            "{rendered}"
        );
        assert!(
            lines.contains(&"gaps timing: journey_step 1 pass 0.600s"),
            "{rendered}"
        );
        assert!(
            lines.contains(&"gaps timing: journey_step 2 fail 0.500s"),
            "{rendered}"
        );
        assert!(lines.contains(&"gaps timing: ledger 0.017s"), "{rendered}");
        assert!(lines.contains(&"gaps timing: total 6.700s"), "{rendered}");
    }
}
