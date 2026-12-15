use super::*;
use serde_json::Value;
use std::{sync::atomic::Ordering, time::Duration};
use tokio::task::JoinHandle;

type Call = JoinHandle<Result<Value, crate::store::db::DbError>>;

pub(super) async fn waiting_or_result(
    engine: &Engine<FakeAdapter>,
    call: &mut Call,
    count: usize,
) -> Option<Value> {
    let mut observed = engine.fixture_admission_waiting();
    tokio::select! {
        biased;
        result = call => Some(result.unwrap().unwrap()),
        result = tokio::time::timeout(Duration::from_secs(2), observed.wait_for(|n| *n >= count)) => {
            result.expect("admission must either wait or produce its refusal").unwrap();
            None
        }
    }
}

async fn fifo(count: usize) {
    let (_temp, engine, adapter, task) = fixture().await;
    adapter.hold_next_input.store(true, Ordering::SeqCst);
    let mut handles = Vec::new();
    let mut early = Vec::new();
    let mut requests = Vec::new();
    for i in 0..count {
        let mut input = send(&engine);
        input.input.body = format!("fifo-body-{i}");
        requests.push(input.input.request_id.as_str().to_owned());
        let e = engine.clone();
        let mut call = tokio::spawn(async move { e.submit(input).await });
        if i == 0 {
            adapter.started.acquire().await.unwrap().forget();
        } else if let Some(value) = waiting_or_result(&engine, &mut call, i).await {
            early.push(value);
            continue;
        }
        handles.push(call);
    }
    let before = adapter.writes.lock().unwrap().len();
    let worker_seats = engine.workers.available_permits();
    adapter.input_release.add_permits(1);
    let mut outcomes = early;
    for call in handles {
        outcomes.push(call.await.unwrap().unwrap());
    }
    engine.shutdown().await.unwrap();
    drop(engine);
    task.join().await.unwrap();
    let writes = adapter.writes.lock().unwrap().clone();
    assert_eq!(
        before, 1,
        "queued sends must not type while the head is held"
    );
    assert_eq!(
        worker_seats,
        MAX_ACTIVE - 1,
        "same-target waiters must leave worker capacity free"
    );
    assert_eq!(outcomes.len(), count);
    assert!(
        outcomes.iter().all(|v| v["delivery_status"] == "submitted"),
        "{outcomes:?}"
    );
    assert_eq!(writes.len(), count);
    for (i, text) in writes.iter().enumerate() {
        assert!(
            text.ends_with(&format!("\n\nfifo-body-{i}")),
            "wrong FIFO order: {writes:?}"
        );
    }
    let mut reader = crate::store::db::open_query_readonly_at(&adapter.path)
        .await
        .unwrap();
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT request_id,state FROM v4_attempts ORDER BY local_order")
            .fetch_all(&mut reader)
            .await
            .unwrap();
    reader.close().await.unwrap();
    assert_eq!(
        rows,
        requests
            .into_iter()
            .map(|id| (id, "submitted".into()))
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn send_wait_three_senders_are_fifo_with_one_effect_each() {
    fifo(3).await;
}
#[tokio::test]
async fn send_wait_five_senders_are_fifo_with_one_effect_each() {
    fifo(5).await;
}

#[tokio::test]
async fn send_wait_expiry_is_definite_before_client_deadline_and_never_runs_later() {
    let (_temp, engine, adapter, task) = fixture().await;
    let held = engine
        .workers
        .clone()
        .acquire_many_owned(MAX_ACTIVE as u32)
        .await
        .unwrap();
    let input = send(&engine);
    let original = input.clone();
    let e = engine.clone();
    let started = Instant::now();
    let mut call = tokio::spawn(async move { e.submit(input).await });
    let early = waiting_or_result(&engine, &mut call, 1).await;
    let value = if let Some(value) = early {
        value
    } else {
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(25)).await;
        tokio::time::resume();
        call.await.unwrap().unwrap()
    };
    let elapsed = started.elapsed();
    drop(held);
    let replay = engine.submit(original).await.unwrap();
    engine.shutdown().await.unwrap();
    drop(engine);
    task.join().await.unwrap();
    assert_eq!(value["error"]["code"], "overloaded", "{value}");
    assert_eq!(value["error"]["context"]["effect"], "not_submitted");
    assert!(
        elapsed >= Duration::from_secs(25),
        "immediate refusal at {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(35),
        "caller deadline must have margin: {elapsed:?}"
    );
    assert_eq!(replay, value);
    assert!(adapter.writes.lock().unwrap().is_empty());
    let mut r = crate::store::db::open_query_readonly_at(&adapter.path)
        .await
        .unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM v4_attempts WHERE state='failed'")
            .fetch_one(&mut r)
            .await
            .unwrap(),
        1
    );
    r.close().await.unwrap();
}

#[tokio::test]
async fn send_wait_preparation_time_consumes_the_original_call_budget() {
    let (_temp, engine, adapter, task) = fixture().await;
    let held = engine
        .workers
        .clone()
        .acquire_many_owned(MAX_ACTIVE as u32)
        .await
        .unwrap();
    let input = send(&engine);
    let original = input.clone();
    let started = Instant::now();
    let deadline = started + Duration::from_secs(35);
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(8)).await;
    tokio::time::resume();
    let e = engine.clone();
    let mut call = tokio::spawn(async move { e.fixture_submit_before(input, deadline).await });
    let early = waiting_or_result(&engine, &mut call, 1).await;
    let value = if let Some(value) = early {
        value
    } else {
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(17)).await;
        tokio::time::resume();
        call.await.unwrap().unwrap()
    };
    let elapsed = started.elapsed();
    drop(held);
    let replay = engine.submit(original).await.unwrap();
    engine.shutdown().await.unwrap();
    drop(engine);
    task.join().await.unwrap();
    assert_eq!(value["error"]["code"], "overloaded", "{value}");
    assert_eq!(value["error"]["context"]["effect"], "not_submitted");
    assert!(
        elapsed >= Duration::from_secs(25) && elapsed < Duration::from_secs(30),
        "pre-work must consume the queue window: {elapsed:?}"
    );
    assert_eq!(replay, value);
    assert!(adapter.writes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn send_wait_shutdown_refuses_waiters_without_a_ledger_hole() {
    let (_temp, engine, adapter, task) = fixture().await;
    adapter.hold_next_input.store(true, Ordering::SeqCst);
    let e = engine.clone();
    let input = send(&engine);
    let first = tokio::spawn(async move { e.submit(input).await });
    adapter.started.acquire().await.unwrap().forget();
    let e = engine.clone();
    let input = send(&engine);
    let mut second = tokio::spawn(async move { e.submit(input).await });
    let early = waiting_or_result(&engine, &mut second, 1).await;
    adapter.input_release.add_permits(1);
    engine.shutdown().await.unwrap();
    let _ = first.await.unwrap().unwrap();
    let result = match early {
        Some(value) => value,
        None => second.await.unwrap().unwrap(),
    };
    drop(engine);
    task.join().await.unwrap();
    assert_eq!(result["error"]["code"], "shutting_down", "{result}");
    assert_eq!(result["error"]["context"]["effect"], "not_submitted");
    assert_eq!(adapter.writes.lock().unwrap().len(), 1);
    let mut r = crate::store::db::open_query_readonly_at(&adapter.path)
        .await
        .unwrap();
    let rows: Vec<(String, Option<String>)> =
        sqlx::query_as("SELECT state,error_code FROM v4_attempts ORDER BY local_order")
            .fetch_all(&mut r)
            .await
            .unwrap();
    r.close().await.unwrap();
    assert_eq!(
        rows,
        vec![
            ("submitted".into(), None),
            ("failed".into(), Some("shutting_down".into()))
        ]
    );
}

#[tokio::test]
async fn send_wait_reads_blocked_state_only_after_the_wait() {
    let (_temp, engine, adapter, task) = fixture().await;
    adapter.hold_next_input.store(true, Ordering::SeqCst);
    let e = engine.clone();
    let input = send(&engine);
    let first = tokio::spawn(async move { e.submit(input).await });
    adapter.started.acquire().await.unwrap().forget();
    let e = engine.clone();
    let input = send(&engine);
    let mut second = tokio::spawn(async move { e.submit(input).await });
    let early = waiting_or_result(&engine, &mut second, 1).await;
    *adapter.state.lock().unwrap() = Ok(Some(ProgramStatus {
        state: "blocked".into(),
        kind: Some("question".into()),
        msg: Some("owned question".into()),
    }));
    adapter.input_release.add_permits(1);
    let first = first.await.unwrap().unwrap();
    let result = match early {
        Some(value) => value,
        None => second.await.unwrap().unwrap(),
    };
    engine.shutdown().await.unwrap();
    drop(engine);
    task.join().await.unwrap();
    assert_eq!(first["delivery_status"], "submitted");
    assert_eq!(result["error"]["code"], "agent_blocked", "{result}");
    assert_eq!(result["error"]["context"]["effect"], "not_submitted");
    assert_eq!(adapter.writes.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn send_wait_cancelled_waiter_never_runs_after_release() {
    let (_temp, engine, adapter, task) = fixture().await;
    adapter.hold_next_input.store(true, Ordering::SeqCst);
    let e = engine.clone();
    let mut input = send(&engine);
    input.input.body = "head".into();
    let first = tokio::spawn(async move { e.submit(input).await });
    adapter.started.acquire().await.unwrap().forget();
    let e = engine.clone();
    let mut input = send(&engine);
    input.input.body = "cancelled".into();
    let mut second = tokio::spawn(async move { e.submit(input).await });
    let early = waiting_or_result(&engine, &mut second, 1).await;
    if early.is_none() {
        second.abort();
        assert!(second.await.is_err());
    }
    adapter.input_release.add_permits(1);
    let first = first.await.unwrap().unwrap();
    let mut last = send(&engine);
    last.input.body = "after-cancel".into();
    let last = engine.submit(last).await.unwrap();
    engine.shutdown().await.unwrap();
    drop(engine);
    task.join().await.unwrap();
    assert!(
        early.is_none(),
        "the cancelled call must have been queued, not refused immediately"
    );
    assert_eq!(first["delivery_status"], "submitted");
    assert_eq!(last["delivery_status"], "submitted");
    {
        let writes = adapter.writes.lock().unwrap();
        assert_eq!(writes.len(), 2);
        assert!(writes[0].ends_with("\n\nhead"));
        assert!(writes[1].ends_with("\n\nafter-cancel"));
    }
    let mut r = crate::store::db::open_query_readonly_at(&adapter.path)
        .await
        .unwrap();
    let states: Vec<String> =
        sqlx::query_scalar("SELECT state FROM v4_attempts ORDER BY local_order")
            .fetch_all(&mut r)
            .await
            .unwrap();
    r.close().await.unwrap();
    assert_eq!(states, ["submitted", "failed", "submitted"]);
}

#[tokio::test]
async fn send_wait_a_ready_permit_at_expiry_cannot_start_input() {
    let (_temp, engine, adapter, task) = fixture().await;
    let held = engine
        .workers
        .clone()
        .acquire_many_owned(MAX_ACTIVE as u32)
        .await
        .unwrap();
    let pacer = super::super::test_polling::Pacer::default();
    let control = pacer.clone();
    let e = engine.clone();
    let input = send(&engine);
    let started = Instant::now();
    let mut call = tokio::spawn(async move {
        pacer
            .wait(e.submit(input), started + Duration::from_secs(35))
            .await
    });
    let early = waiting_or_result(&engine, &mut call, 1).await;
    let result = if let Some(value) = early {
        drop(held);
        value
    } else {
        control.held.send_replace(true);
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(25)).await;
        drop(held);
        tokio::time::resume();
        control.held.send_replace(false);
        call.await.unwrap().unwrap()
    };
    let elapsed = started.elapsed();
    engine.shutdown().await.unwrap();
    drop(engine);
    task.join().await.unwrap();
    assert_eq!(result["error"]["code"], "overloaded", "{result}");
    assert!(elapsed >= Duration::from_secs(25));
    assert_eq!(result["error"]["context"]["effect"], "not_submitted");
    assert!(adapter.writes.lock().unwrap().is_empty());
}
