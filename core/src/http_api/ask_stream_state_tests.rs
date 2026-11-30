use super::*;
use tokio::sync::{oneshot, Semaphore};

fn tokens() -> StreamTokens {
    StreamTokens {
        key: CancellationToken::new(),
        api_enabled: CancellationToken::new(),
        stop: CancellationToken::new(),
        disconnected: CancellationToken::new(),
    }
}

fn progress() -> Progress {
    Progress {
        replace: false,
        id: "stream-test".into(),
        stage: "answering".into(),
        delta: None,
        reasoning_delta: None,
        reasoning_block: None,
        count: 0,
        tool: None,
    }
}

async fn read_events(response: super::super::HttpResponse) -> Vec<(String, Value)> {
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    std::str::from_utf8(&bytes)
        .unwrap()
        .split_terminator("\n\n")
        .map(|frame| {
            let (name, data) = frame
                .strip_prefix("event: ")
                .unwrap()
                .split_once("\ndata: ")
                .unwrap();
            (name.to_owned(), serde_json::from_str(data).unwrap())
        })
        .collect()
}

#[tokio::test(start_paused = true)]
async fn streaming_replacements_count_only_current_answer() {
    let response = stream_response(
        Instant::now() + Duration::from_secs(120),
        tokens(),
        |events, _| {
            tokio::spawn(async move {
                for (index, letter) in ["a", "b", "c", "d"].into_iter().enumerate() {
                    events.send(Progress {
                        replace: index > 0,
                        delta: Some(letter.repeat(170 * 1024)),
                        ..progress()
                    });
                }
                events.send(Progress {
                    delta: Some("!".into()),
                    ..progress()
                });
                let mut done = json!({"answer":"d".repeat(170 * 1024) + "!", "citations":[]});
                add_excerpts(&mut done, [], sag_protocol::MAX_RESPONSE as usize).map(|()| done)
            })
        },
    );
    let frames = read_events(response).await;
    let mut answer = String::new();
    let mut replacements = 0;
    for (name, value) in &frames[..frames.len() - 1] {
        match name.as_str() {
            "answer" => {
                if value["replace"] == true {
                    answer.clear();
                    replacements += 1;
                }
                answer.push_str(value["delta"].as_str().unwrap());
            }
            "stage" => {}
            _ => panic!("unexpected event: {name}"),
        }
    }
    assert_eq!(replacements, 3);
    let (name, done) = frames.last().unwrap();
    assert_eq!(name, "done");
    assert_eq!(done["answer"].as_str(), Some(answer.as_str()));
}

#[tokio::test(start_paused = true)]
async fn streaming_oversized_replacement_is_dropped_and_cancels_worker() {
    let (cancelled, observed_cancel) = oneshot::channel();
    let response = stream_response(
        Instant::now() + Duration::from_secs(120),
        tokens(),
        |events, cancel| {
            tokio::spawn(async move {
                events.send(Progress {
                    replace: true,
                    delta: Some("x".repeat(sag_protocol::MAX_RESPONSE as usize + 1)),
                    ..progress()
                });
                cancel.cancelled().await;
                cancelled.send(()).unwrap();
                Err(ApiError::stopped())
            })
        },
    );
    let frames = read_events(response).await;
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].0, "error");
    assert_eq!(frames[0].1["status"], 502);
    assert_eq!(frames[0].1["code"], "ask_response_too_large");
    observed_cancel.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn streaming_reasoning_budget_drops_only_reasoning_after_limit() {
    let response = stream_response(
        Instant::now() + Duration::from_secs(120),
        tokens(),
        |events, _| {
            tokio::spawn(async move {
                for delta in ["r".repeat(MAX_REASONING_BYTES - 1), "界".into()] {
                    events.send(Progress {
                        reasoning_delta: Some(delta),
                        ..progress()
                    });
                }
                // Suppressed reasoning must not fill the bounded progress queue.
                for _ in 0..300 {
                    events.send(Progress {
                        reasoning_delta: Some("s".into()),
                        ..progress()
                    });
                }
                events.send(Progress {
                    stage: "finishing".into(),
                    reasoning_delta: Some("hidden".into()),
                    ..progress()
                });
                events.send(Progress {
                    delta: Some("visible".into()),
                    reasoning_delta: Some("also hidden".into()),
                    ..progress()
                });
                Ok(json!({"answer":"visible"}))
            })
        },
    );
    let frames = read_events(response).await;
    let reasoning: Vec<_> = frames
        .iter()
        .filter(|(name, _)| name == "reasoning")
        .collect();
    assert_eq!(reasoning.len(), 1);
    assert_eq!(
        reasoning[0].1["delta"].as_str().unwrap().len(),
        MAX_REASONING_BYTES - 1
    );
    assert!(frames
        .iter()
        .any(|(name, value)| name == "stage" && value["stage"] == "finishing"));
    assert!(frames
        .iter()
        .any(|(name, value)| name == "answer" && value["delta"] == "visible"));
    assert_eq!(frames.last().unwrap().0, "done");
    assert_eq!(frames.last().unwrap().1["answer"], "visible");
}

#[tokio::test(start_paused = true)]
async fn streaming_deadline_returns_504_while_worker_ignores_cancel() {
    assert_stream_deadline(0).await;
}

#[tokio::test(start_paused = true)]
async fn streaming_deadline_takes_priority_over_queued_progress() {
    assert_stream_deadline(200).await;
}

async fn assert_stream_deadline(queued: usize) {
    let slots = Arc::new(Semaphore::new(1));
    let permit = slots.clone().try_acquire_owned().unwrap();
    let (ready, started) = oneshot::channel();
    let (release, wait) = oneshot::channel();
    let duration = Duration::from_secs(120);
    let response = stream_response(Instant::now() + duration, tokens(), |events, cancel| {
        tokio::spawn(async move {
            let _permit = permit;
            for count in 0..queued {
                events.send(Progress {
                    count,
                    ..progress()
                });
            }
            assert_eq!(
                events.sender.max_capacity() - events.sender.capacity(),
                queued
            );
            ready.send(cancel).unwrap();
            wait.await.unwrap(); // Simulate a worker blocked in an uncancellable operation.
            Ok(json!({"answer":"too late"}))
        })
    });
    let cancel = started.await.unwrap();
    let tick = Duration::from_secs(1);
    tokio::time::advance(duration - tick).await;
    assert!(!cancel.is_cancelled());
    tokio::time::advance(tick).await;
    // The timeout must be resolved without polling the response body.
    tokio::time::timeout(tick, cancel.cancelled())
        .await
        .unwrap();
    let frames = tokio::time::timeout(tick, read_events(response))
        .await
        .unwrap();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].0, "error");
    assert_eq!(frames[0].1["status"], 504);
    assert_eq!(frames[0].1["code"], "ask_timeout");
    assert_eq!(slots.available_permits(), 0);
    release.send(()).unwrap();
    let _permit = slots.acquire().await.unwrap();
}
