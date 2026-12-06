//! Named timer, task and settings scenarios for the checkpoint contract.
use super::*;

const COMMANDS: usize = 0;
const TASKS: usize = 1;
const DURATIONS: usize = 2;
const AUTO_START: usize = 3;

/// A signed-out session: one focus timer toggled `toggles` times, with a task
/// edit and a settings change every few taps.
fn signed_out_taps(device: &mut Device, toggles: usize) -> Queues {
    let mut queues = Queues::default();
    let spec = TimerSpec::focus(25).on("Write");
    queues.push(TASKS, device.task("upsert", "Write", ""));
    queues.push(COMMANDS, device.wait(1_000).command("t1", "start", &spec));
    for toggle in 0..toggles {
        let kind = if toggle % 2 == 0 { "pause" } else { "resume" };
        queues.push(COMMANDS, device.wait(1_000).command("t1", kind, &spec));
        if toggle % 7 == 0 {
            let duration = 60_000 * (1 + toggle as i64 % 30);
            queues.push(DURATIONS, device.wait(0).duration("short_break", duration));
            queues.push(AUTO_START, device.wait(0).auto_start(toggle % 2 == 0));
        }
    }
    queues
}

#[test]
fn hundreds_of_signed_out_taps_fold_into_the_base() {
    let mut device = Device::new("device-a");
    let pending = signed_out_taps(&mut device, 400);
    let spec = TimerSpec::focus(25).on("Write");
    let mut later = Queues::default();
    later.push(COMMANDS, device.wait(1_000).command("t1", "pause", &spec));
    later.push(COMMANDS, device.wait(1_000).command("t1", "finish", &spec));
    later.push(COMMANDS, device.wait(1_000).command("t1", "clear", &spec));
    later.push(COMMANDS, device.wait(1_000).command("t2", "start", &spec));
    let output = assert_contract(&empty_base(), &pending, &later, device.wall);
    assert_eq!(folded_count(&output), pending.len());
    assert_eq!(output["checkpoint"]["canonicalTimer"]["status"], "running");
}

#[test]
fn a_folded_running_timer_still_ends_at_its_deadline() {
    let mut device = Device::new("device-a");
    let mut pending = Queues::default();
    let spec = TimerSpec::focus(1);
    pending.push(COMMANDS, device.command("t1", "start", &spec));
    pending.push(DURATIONS, device.wait(5_000).duration("focus", 120_000));
    let output = assert_contract(
        &empty_base(),
        &pending,
        &Queues::default(),
        WALL + 10 * MINUTE,
    );
    assert_eq!(folded_count(&output), 2);
    assert_eq!(output["checkpoint"]["canonicalTimer"]["status"], "running");
    let mut later = Queues::default();
    later.push(
        COMMANDS,
        device.wait(30 * MINUTE).command("t2", "start", &spec),
    );
    assert_contract(&empty_base(), &pending, &later, device.wall);
}

#[test]
fn a_timer_that_ended_by_deadline_at_the_boundary_is_not_a_base() {
    let mut device = Device::new("device-a");
    let mut pending = Queues::default();
    let spec = TimerSpec::focus(1);
    pending.push(COMMANDS, device.command("t1", "start", &spec));
    // The task edit is the newest timed item, two minutes after a
    // one-minute timer started, so the timer is completed at the boundary.
    pending.push(TASKS, device.wait(2 * MINUTE).task("upsert", "Read", ""));
    let output = assert_contract(&empty_base(), &pending, &Queues::default(), device.wall);
    assert_eq!(folded_count(&output), 0);
    assert_eq!(output["checkpoint"], empty_base());
}

#[test]
fn a_finished_timer_keeps_its_finish_queued() {
    let mut device = Device::new("device-a");
    let mut pending = Queues::default();
    let spec = TimerSpec::focus(25);
    pending.push(COMMANDS, device.command("t1", "start", &spec));
    pending.push(COMMANDS, device.wait(MINUTE).command("t1", "finish", &spec));
    let mut later = Queues::default();
    later.push(COMMANDS, device.wait(MINUTE).command("t1", "clear", &spec));
    later.push(COMMANDS, device.wait(MINUTE).command("t2", "start", &spec));
    let output = assert_contract(&empty_base(), &pending, &later, device.wall);
    let finish = &pending.0[COMMANDS][1]["id"];
    assert_eq!(
        output["folded"]["commands"],
        json!([pending.0[COMMANDS][0]["id"]])
    );
    assert!(
        !output["folded"]["commands"]
            .as_array()
            .unwrap()
            .contains(finish)
    );
}

#[test]
fn a_cleared_timer_folds_into_history() {
    let mut device = Device::new("device-a");
    let mut pending = Queues::default();
    let spec = TimerSpec::focus(25).on("Write");
    for kind in ["start", "finish", "clear"] {
        pending.push(COMMANDS, device.wait(MINUTE).command("t1", kind, &spec));
    }
    let mut later = Queues::default();
    later.push(COMMANDS, device.wait(MINUTE).command("t2", "start", &spec));
    later.push(COMMANDS, device.wait(MINUTE).command("t2", "cancel", &spec));
    let output = assert_contract(&empty_base(), &pending, &later, device.wall);
    assert_eq!(folded_count(&output), 3);
    assert!(output["checkpoint"]["canonicalTimer"].is_null());
    assert_eq!(output["checkpoint"]["history"][0]["timerId"], "t1");
}

#[test]
fn a_kept_command_for_a_folded_history_row_blocks_the_fold() {
    let mut device = Device::new("device-a");
    let mut pending = Queues::default();
    let spec = TimerSpec::focus(25);
    pending.push(COMMANDS, device.command("t1", "start", &spec));
    pending.push(COMMANDS, device.wait(MINUTE).command("t1", "pause", &spec));
    pending.push(COMMANDS, device.wait(MINUTE).command("t2", "start", &spec));
    // Resuming the superseded first timer revives its session, which a base
    // keeps only as a history row.
    pending.push(COMMANDS, device.wait(MINUTE).command("t1", "resume", &spec));
    pending.push(COMMANDS, device.wait(MINUTE).command("t1", "finish", &spec));
    assert_contract(&empty_base(), &pending, &Queues::default(), device.wall);
}

#[test]
fn a_rename_before_the_start_folds_with_the_running_timer() {
    let mut device = Device::new("device-a");
    let mut pending = Queues::default();
    pending.push(TASKS, device.task("upsert", "Café", ""));
    pending.push(
        TASKS,
        device.wait(MINUTE).task("rename", "Café", "Espresso"),
    );
    let spec = TimerSpec::focus(25).on("Espresso");
    pending.push(COMMANDS, device.wait(MINUTE).command("t1", "start", &spec));
    let mut later = Queues::default();
    later.push(COMMANDS, device.wait(MINUTE).command("t1", "finish", &spec));
    later.push(
        TASKS,
        device.wait(MINUTE).task("rename", "Espresso", "Latte"),
    );
    let output = assert_contract(&empty_base(), &pending, &later, device.wall);
    assert_eq!(folded_count(&output), 3);
}

#[test]
fn a_rename_after_the_start_stays_queued_with_that_start() {
    let mut device = Device::new("device-a");
    let mut pending = Queues::default();
    let spec = TimerSpec::focus(25).on("Café");
    for kind in ["start", "finish", "clear"] {
        pending.push(COMMANDS, device.wait(MINUTE).command("t0", kind, &spec));
    }
    pending.push(TASKS, device.wait(MINUTE).task("upsert", "Café", ""));
    pending.push(COMMANDS, device.wait(MINUTE).command("t1", "start", &spec));
    pending.push(
        TASKS,
        device.wait(MINUTE).task("rename", "Café", "Espresso"),
    );
    let mut later = Queues::default();
    later.push(COMMANDS, device.wait(MINUTE).command("t1", "finish", &spec));
    let output = assert_contract(&empty_base(), &pending, &later, device.wall);
    // The first timer and the upsert fold; the second start and the rename
    // that must carry its row once it ends stay queued.
    assert_eq!(output["folded"]["commands"].as_array().unwrap().len(), 3);
    assert_eq!(
        output["folded"]["taskOperations"].as_array().unwrap().len(),
        1
    );
    assert_eq!(
        output["checkpoint"]["history"][0]["taskId"],
        task_id("Café")
    );
}

#[test]
fn a_later_rename_carries_folded_history() {
    let mut device = Device::new("device-a");
    let mut pending = Queues::default();
    pending.push(TASKS, device.task("upsert", "Café", ""));
    let spec = TimerSpec::focus(25).on("Café");
    for kind in ["start", "finish", "clear"] {
        pending.push(COMMANDS, device.wait(MINUTE).command("t1", kind, &spec));
    }
    let mut later = Queues::default();
    later.push(
        TASKS,
        device.wait(MINUTE).task("rename", "Café", "Espresso"),
    );
    let output = assert_contract(&empty_base(), &pending, &later, device.wall);
    assert_eq!(folded_count(&output), 4);
    let full = apply(&empty_base(), &pending.then(&later), device.wall);
    assert_eq!(full["history"][0]["taskId"], task_id("Espresso"));
}

#[test]
fn a_generated_break_chain_keeps_its_unfinished_tail() {
    let mut device = Device::new("device-a");
    let mut pending = Queues::default();
    let focus = TimerSpec::focus(25);
    let rest = TimerSpec {
        phase: "short_break",
        ..TimerSpec::focus(5)
    };
    pending.push(COMMANDS, device.command("focus-1", "start", &focus));
    // Android sends the finish and the generated break start as one batch;
    // the start depends on the finish.
    pending.push(
        COMMANDS,
        device.wait(MINUTE).command("focus-1", "finish", &focus),
    );
    pending.push(COMMANDS, device.wait(0).command("break-1", "start", &rest));
    let mut later = Queues::default();
    later.push(
        COMMANDS,
        device.wait(MINUTE).command("break-1", "pause", &rest),
    );
    later.push(
        COMMANDS,
        device.wait(MINUTE).command("break-1", "resume", &rest),
    );
    let output = assert_contract(&empty_base(), &pending, &later, device.wall);
    assert_eq!(output["checkpoint"]["canonicalTimer"]["id"], "break-1");
}

#[test]
fn a_canonical_timer_from_the_base_is_never_rewritten() {
    let mut device = Device::new("device-a");
    let spec = TimerSpec::focus(25);
    let mut first = Queues::default();
    first.push(COMMANDS, device.command("t1", "start", &spec));
    let base = checkpoint(&empty_base(), &first, device.wall).unwrap()["checkpoint"].clone();
    let mut pending = Queues::default();
    for kind in ["pause", "resume", "pause"] {
        pending.push(COMMANDS, device.wait(MINUTE).command("t1", kind, &spec));
    }
    let mut later = Queues::default();
    later.push(COMMANDS, device.wait(MINUTE).command("t1", "resume", &spec));
    later.push(
        COMMANDS,
        device.wait(30 * MINUTE).command("t2", "start", &spec),
    );
    let output = assert_contract(&base, &pending, &later, device.wall);
    assert_eq!(folded_count(&output), 3);
    let full = apply(
        &empty_base(),
        &first.then(&pending).then(&later),
        device.wall,
    );
    let part = apply(&output["checkpoint"], &later, device.wall);
    assert_same_projection(&full, &part, &later, "two folds");
}

#[test]
fn settings_only_queues_fold_without_touching_the_timer() {
    let mut device = Device::new("device-a");
    let mut base = empty_base();
    base["canonicalTimer"] = apply(
        &empty_base(),
        &{
            let mut start = Queues::default();
            start.push(
                COMMANDS,
                device.command("t1", "start", &TimerSpec::focus(25)),
            );
            start
        },
        device.wall,
    )["canonicalTimer"]
        .clone();
    let mut pending = Queues::default();
    pending.push(
        DURATIONS,
        device.wait(MINUTE).duration("focus", 30 * MINUTE),
    );
    pending.push(AUTO_START, device.wait(0).auto_start(true));
    let output = assert_contract(&base, &pending, &Queues::default(), device.wall);
    assert_eq!(folded_count(&output), 2);
    assert_eq!(
        output["checkpoint"]["canonicalTimer"],
        base["canonicalTimer"]
    );
}

#[test]
fn an_empty_queue_returns_the_base() {
    let output = checkpoint(&empty_base(), &Queues::default(), WALL).unwrap();
    assert_eq!(output["checkpoint"], empty_base());
    assert_eq!(folded_count(&output), 0);
}

#[test]
fn duplicate_ids_are_rejected_across_the_whole_queue() {
    let mut device = Device::new("device-a");
    let spec = TimerSpec::focus(25);
    let mut pending = Queues::default();
    let start = device.command("t1", "start", &spec);
    pending.push(COMMANDS, start.clone());
    pending.push(COMMANDS, device.wait(MINUTE).command("t1", "pause", &spec));
    let mut duplicate = device.wait(MINUTE).command("t1", "resume", &spec);
    duplicate["id"] = start["id"].clone();
    pending.push(COMMANDS, duplicate);
    assert!(checkpoint(&empty_base(), &pending, device.wall).is_err());
    let mut tasks = Queues::default();
    let upsert = device.task("upsert", "Read", "");
    tasks.push(TASKS, upsert.clone());
    let mut again = device.wait(MINUTE).task("delete", "Read", "");
    again["id"] = upsert["id"].clone();
    tasks.push(TASKS, again);
    assert!(checkpoint(&empty_base(), &tasks, device.wall).is_err());
}

#[test]
fn invalid_input_is_rejected_like_projection_apply() {
    let mut pending = Queues::default();
    let mut device = Device::new("device-a");
    let mut command = device.command("t1", "start", &TimerSpec::focus(25));
    command["plannedDurationMs"] = json!(1);
    pending.push(COMMANDS, command);
    assert!(checkpoint(&empty_base(), &pending, WALL).is_err());
    let input = json!({"base": empty_base(), "pending": {}, "now": time(WALL), "extra": 1});
    assert!(call("projection.checkpoint.v1", &input).is_err());
}

#[test]
fn a_kept_rename_that_happened_before_the_boundary_moves_the_boundary_back() {
    let mut device = Device::new("device-a");
    let mut pending = Queues::default();
    pending.push(TASKS, device.task("upsert", "Café", ""));
    let spec = TimerSpec::focus(25).on("Café");
    let start = device.wait(MINUTE).wall;
    pending.push(COMMANDS, device.command("t1", "start", &spec));
    pending.push(COMMANDS, device.wait(MINUTE).command("t1", "pause", &spec));
    pending.push(COMMANDS, device.wait(MINUTE).command("t1", "resume", &spec));
    pending.push(COMMANDS, device.wait(MINUTE).command("t1", "finish", &spec));
    // Sent late: its clock follows the finish, but it happened while the
    // timer was paused, after the start and before the resume.
    let mut rename = device.wait(MINUTE).task("rename", "Café", "Espresso");
    rename["occurredAt"] = json!(time(start + 90_000));
    pending.push(TASKS, rename);
    let output = assert_contract(&empty_base(), &pending, &Queues::default(), device.wall);
    // Folding up to the resume would forget the real start of the timer.
    assert_eq!(output["checkpoint"]["canonicalTimer"]["status"], "paused");
    let full = apply(&empty_base(), &pending, device.wall);
    assert_eq!(full["history"][0]["taskId"], task_id("Espresso"));
}

#[test]
fn a_timer_revived_from_base_history_is_not_a_base() {
    let mut device = Device::new("device-a");
    let spec = TimerSpec::focus(25);
    let mut first = Queues::default();
    first.push(COMMANDS, device.command("t1", "start", &spec));
    first.push(COMMANDS, device.wait(MINUTE).command("t1", "pause", &spec));
    first.push(COMMANDS, device.wait(MINUTE).command("t2", "start", &spec));
    let base = checkpoint(&empty_base(), &first, device.wall).unwrap()["checkpoint"].clone();
    assert_eq!(base["history"][0]["timerId"], "t1", "{base}");
    let mut pending = Queues::default();
    pending.push(COMMANDS, device.wait(MINUTE).command("t1", "resume", &spec));
    let mut later = Queues::default();
    later.push(COMMANDS, device.wait(MINUTE).command("t1", "pause", &spec));
    later.push(COMMANDS, device.wait(MINUTE).command("t1", "finish", &spec));
    let output = assert_contract(&base, &pending, &later, device.wall);
    assert_eq!(folded_count(&output), 0);
}

#[test]
fn duplicate_ids_on_both_sides_of_a_boundary_are_rejected() {
    let spec = TimerSpec::focus(25);
    for queue in [TASKS, DURATIONS, AUTO_START] {
        let mut device = Device::new("device-a");
        let mut pending = Queues::default();
        pending.push(COMMANDS, device.command("t1", "start", &spec));
        let first = match queue {
            TASKS => device.wait(MINUTE).task("upsert", "Read", ""),
            DURATIONS => device.wait(MINUTE).duration("focus", 30 * MINUTE),
            _ => device.wait(MINUTE).auto_start(true),
        };
        pending.push(queue, first.clone());
        // The finish blocks the full fold, so only a fold before it is tried.
        pending.push(COMMANDS, device.wait(MINUTE).command("t1", "finish", &spec));
        let mut again = match queue {
            TASKS => device.wait(MINUTE).task("delete", "Read", ""),
            DURATIONS => device.wait(MINUTE).duration("focus", 20 * MINUTE),
            _ => device.wait(MINUTE).auto_start(false),
        };
        again["id"] = first["id"].clone();
        pending.push(queue, again);
        let error = checkpoint(&empty_base(), &pending, device.wall).unwrap_err();
        assert!(error.contains("identities"), "{queue}: {error}");
    }
}
