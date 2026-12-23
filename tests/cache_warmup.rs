//! #847: every file's first call shares the run's prompt prefix (base
//! prompt, whole diff, repository notes), but the provider writes a cache
//! entry only when a request finishes. Fanned out at once, no call could
//! read what another wrote. One call goes first, alone, and the rest wait
//! for it to complete; then they still run in parallel.

mod support;

use std::time::Duration;

/// How long the mock holds each response. Long enough that calls started
/// together are visibly in flight together, and that one started after
/// another completed is visibly later. 1.5 s, not less: the overlap check's
/// only margin is this hold, and a loaded CI runner can stall a thread.
const DELAY: Duration = Duration::from_millis(1500);

#[test]
fn the_first_axis_call_completes_before_the_rest_fan_out_in_parallel() {
    the_first_call_goes_alone("rust_unwrap_finding", &["--axes", "correctness"], 1);
}

/// The files of a `--deep` run share the same prefix. Each takes three calls
/// here: the loop, the candidates turn and the verify turn.
#[test]
fn the_first_deep_call_completes_before_the_rest_fan_out_in_parallel() {
    the_first_call_goes_alone("deep_unwrap_candidates", &["--deep"], 3);
}

fn the_first_call_goes_alone(cassette: &str, mode: &[&str], calls_per_file: usize) {
    let tmp = tempfile::tempdir().unwrap();
    let files: Vec<_> = ["a.rs", "b.rs", "c.rs", "d.rs"]
        .iter()
        .map(|n| {
            let p = tmp.path().join(n);
            std::fs::write(
                &p,
                "fn changed(text: &str) -> i32 {\n    text.len() as i32\n}\n",
            )
            .unwrap();
            p
        })
        .collect();
    let home = tempfile::tempdir().unwrap();

    let (out, sent) = support::with_cassette_timed(home.path(), cassette, DELAY, |mut cmd| {
        cmd.args(["review", "--json", "--skip-context7"])
            .args(mode)
            .args(["--parallel", "4"])
            .args(&files)
            .output()
            .unwrap()
    });
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        matches!(out.status.code(), Some(0..=2)),
        "review failed: {stderr}"
    );
    assert_eq!(sent.len(), files.len() * calls_per_file, "{stderr}");

    let at: Vec<Duration> = sent.iter().map(|(t, _)| *t).collect();
    // The warm-up completed (left the mock at at[0] + DELAY) before any
    // other call arrived.
    assert!(
        at[1] >= at[0] + DELAY,
        "a second call started before the first completed: arrivals {at:?}"
    );
    // The rest are still parallel: the next two were in flight together.
    assert!(
        at[2] < at[1] + DELAY,
        "calls after the warm-up ran one at a time: arrivals {at:?}"
    );
}
