use super::*;

struct Events {
    response: reqwest::Response,
    buffered: Vec<u8>,
}

impl Events {
    fn new(response: reqwest::Response) -> Self {
        assert_eq!(response.status(), 200);
        assert_eq!(
            response.headers()["content-type"],
            "text/event-stream; charset=utf-8"
        );
        assert_eq!(response.headers()["cache-control"], "no-cache");
        Self {
            response,
            buffered: vec![],
        }
    }

    async fn next(&mut self) -> Option<(String, Value)> {
        loop {
            if let Some(end) = self.buffered.windows(2).position(|bytes| bytes == b"\n\n") {
                let frame = String::from_utf8(self.buffered[..end].to_vec()).unwrap();
                self.buffered.drain(..end + 2);
                if frame == ": ping" {
                    return Some(("ping".into(), Value::Null));
                }
                let name = frame
                    .lines()
                    .find_map(|line| line.strip_prefix("event: "))
                    .unwrap();
                let data = frame
                    .lines()
                    .find_map(|line| line.strip_prefix("data: "))
                    .unwrap();
                return Some((name.into(), serde_json::from_str(data).unwrap()));
            }
            let bytes = self.response.chunk().await.unwrap()?;
            self.buffered.extend_from_slice(&bytes);
        }
    }

    async fn all(mut self) -> Vec<(String, Value)> {
        let mut result = vec![];
        while let Some(item) = self.next().await {
            result.push(item);
        }
        result
    }
}

async fn send_deltas(
    mut stream: tokio::net::TcpStream,
    deltas: &[Value],
    resume: Option<tokio::sync::oneshot::Receiver<()>>,
) {
    let mut body = String::new();
    for delta in deltas {
        body.push_str(&format!(
            "data: {}\n\n",
            json!({"choices":[{"delta":delta}]})
        ));
    }
    body.push_str(&format!(
        "data: {}\n\ndata: [DONE]\n\n",
        json!({"choices":[],"usage":{"prompt_tokens":42,"completion_tokens":7}})
    ));
    stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()).as_bytes()).await.unwrap();
    let split = if let Some(resume) = resume {
        let split = body.find("\"content\":\"完整\"").unwrap();
        let split = split + body[split..].find("\n\n").unwrap() + 2;
        stream.write_all(&body.as_bytes()[..split]).await.unwrap();
        resume.await.unwrap();
        split
    } else {
        0
    };
    stream.write_all(&body.as_bytes()[split..]).await.unwrap();
}

#[tokio::test]
async fn streaming_native_progress_reasoning_answer_and_done_match_json() {
    let f = Fixture::new().await;
    let key = f.key("stream").await;
    let listener = prepare_answer(&f, false).await;
    let (resume, hold) = tokio::sync::oneshot::channel();
    let model = tokio::spawn(async move {
        for gate in [Some(hold), None] {
            let (stream, _) = next_request(&listener).await;
            send_deltas(
                stream,
                &[
                    json!({"reasoning_content":"先分析"}),
                    json!({"reasoning_content":"再回答"}),
                    json!({"content":"完整"}),
                    json!({"content":"答案"}),
                ],
                gate,
            )
            .await;
        }
    });
    let secret = key["key"].as_str().unwrap();
    let mut stream =
        Events::new(ask(&f.url, secret, json!({"question":"hello","stream":true})).await);
    let mut events = vec![];
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(frame) = stream.next().await {
            let answer = frame.0 == "answer";
            events.push(frame);
            if answer {
                return;
            }
        }
        panic!("stream ended before its first answer event");
    })
    .await
    .unwrap();
    assert_eq!(events.last().unwrap().1["delta"], "完整");
    resume.send(()).unwrap();
    events.extend(stream.all().await);
    assert_eq!(events.first().unwrap().0, "stage");
    let reasoning = events
        .iter()
        .filter(|(name, _)| name == "reasoning")
        .map(|(_, value)| value["delta"].as_str().unwrap())
        .collect::<String>();
    assert_eq!(reasoning, "先分析再回答");
    let answer = events
        .iter()
        .filter(|(name, _)| name == "answer")
        .map(|(_, value)| value["delta"].as_str().unwrap())
        .collect::<String>();
    assert_eq!(answer, "完整答案");
    let (name, mut done) = events.pop().unwrap();
    assert_eq!(name, "done");
    assert_eq!(done["answer"], answer);
    let mut json = ask(&f.url, secret, json!({"question":"hello"}))
        .await
        .json::<Value>()
        .await
        .unwrap();
    assert!(done["elapsed_ms"].is_u64() && json["elapsed_ms"].is_u64());
    done.as_object_mut().unwrap().remove("elapsed_ms");
    json.as_object_mut().unwrap().remove("elapsed_ms");
    assert_eq!(done, json);
    assert!(f.service.store.conversations().unwrap().is_empty());
    model.await.unwrap();
    f.finish().await;
}

#[tokio::test]
async fn streaming_tool_start_finish_and_answer_replacement_retain_citations() {
    let f = Fixture::new().await;
    let key = scoped_key(&f, json!([f.a])).await;
    let listener = prepare_answer(&f, false).await;
    let path = f.a.join("sub").join("two.md");
    let model = tokio::spawn(async move {
        let (stream, _) = next_request(&listener).await;
        send_delta(
            stream,
            json!({"tool_calls":[call_tool(0, "sag2_read", json!({"path":path}))]}),
        )
        .await;
        let (stream, _) = next_request(&listener).await;
        // A nonexistent citation makes the native agent replace this draft.
        send_delta(stream, json!({"content":"错误草稿 [99]"})).await;
        let (stream, _) = next_request(&listener).await;
        send_delta(stream, json!({"content":"修正后的结论 [1]"})).await;
    });
    let events = Events::new(
        ask(
            &f.url,
            key["key"].as_str().unwrap(),
            json!({"question":"read it","stream":true}),
        )
        .await,
    )
    .all()
    .await;
    let tools: Vec<_> = events
        .iter()
        .filter(|(name, _)| name == "tool")
        .map(|(_, value)| value)
        .collect();
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0]["id"], tools[1]["id"]);
    assert_eq!(tools[0]["name"], "read");
    assert_eq!(tools[0]["finished"], false);
    assert_eq!(tools[1]["finished"], true);
    for tool in &tools {
        assert!(tool.get("result").is_none() && tool.get("summary").is_none());
        assert!(!tool.to_string().contains("nested steps") && !tool.to_string().contains("two.md"));
    }
    let mut answer = String::new();
    let mut replaced = false;
    for (_, value) in events.iter().filter(|(name, _)| name == "answer") {
        if value["replace"] == true {
            answer.clear();
            replaced = true;
        }
        answer.push_str(value["delta"].as_str().unwrap());
    }
    assert!(replaced);
    assert_eq!(answer, "修正后的结论 [1]");
    let (last, done) = events.last().unwrap();
    assert_eq!(last, "done");
    assert_eq!(done["answer"], answer);
    assert!(done["citations"][0]["excerpt"]
        .as_str()
        .unwrap()
        .contains("nested steps"));
    model.await.unwrap();
    f.finish().await;
}

#[tokio::test]
async fn streaming_idle_ping_then_deadline_error_cancels_model() {
    let f = Fixture::new().await;
    let key = f.key("stream").await["key"].as_str().unwrap().to_owned();
    let listener = prepare_answer(&f, false).await;
    let url = f.url.clone();
    let request =
        tokio::spawn(
            async move { ask(&url, &key, json!({"question":"wait","stream":true})).await },
        );
    let (mut model, _) = next_request(&listener).await;
    let events = Events::new(request.await.unwrap());
    let (ping, mut ping_rx) = tokio::sync::mpsc::unbounded_channel();
    let reader = tokio::spawn(async move {
        let mut events = events;
        let mut frames = vec![];
        while let Some(frame) = events.next().await {
            if frame.0 == "ping" {
                let _ = ping.send(());
            }
            frames.push(frame);
        }
        frames
    });
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(16)).await;
    tokio::task::yield_now().await;
    tokio::time::resume();
    tokio::time::timeout(Duration::from_secs(5), ping_rx.recv())
        .await
        .unwrap()
        .unwrap();
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(106)).await;
    tokio::time::resume();
    let frames = reader.await.unwrap();
    let (name, error) = frames.last().unwrap();
    assert_eq!(name, "error");
    assert_eq!(error["status"], 504);
    assert_eq!(error["code"], "ask_timeout");
    assert!(!frames.iter().any(|(name, _)| name == "done"));
    let mut buffer = [0; 1];
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), model.read(&mut buffer))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    f.finish().await;
}

#[tokio::test]
async fn streaming_disconnect_releases_model_and_ask_slot() {
    let f = Fixture::new().await;
    let key = f.key("stream").await;
    let listener = prepare_answer(&f, false).await;
    let mut caller = tokio::net::TcpStream::connect(f.url.strip_prefix("http://").unwrap())
        .await
        .unwrap();
    let body = r#"{"question":"disconnect","stream":true}"#;
    caller.write_all(format!("POST /v1/ask HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        key["key"].as_str().unwrap(), body.len()).as_bytes()).await.unwrap();
    let (mut model, _) = next_request(&listener).await;
    let mut headers = [0; 4096];
    let n = caller.read(&mut headers).await.unwrap();
    assert!(String::from_utf8_lossy(&headers[..n]).contains("text/event-stream"));
    drop(caller);
    let mut buffer = [0; 1];
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), model.read(&mut buffer))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        while f.service.api.ask_slots.available_permits() != super::super::ask::concurrency_limit()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    f.finish().await;
}

#[tokio::test]
async fn streaming_preflight_errors_still_use_json() {
    let f = Fixture::new().await;
    let key = scoped_key(&f, json!([f.a])).await;
    let secret = key["key"].as_str().unwrap();
    let response = ask(&f.url, "", json!({"question":"hello","stream":true})).await;
    assert_json_error(response, 401).await;
    assert_json_error(
        ask(&f.url, secret, json!({"question":"","stream":true})).await,
        400,
    )
    .await;
    assert_json_error(
        ask(&f.url, secret, json!({"question":"hello","stream":true})).await,
        409,
    )
    .await;
    let _unused_model = prepare_answer(&f, false).await;
    assert_json_error(
        ask(
            &f.url,
            secret,
            json!({"question":"hello","stream":true,"scope":[f.b]}),
        )
        .await,
        403,
    )
    .await;
    assert_json_error(
        ask(
            &f.url,
            secret,
            json!({"question":"x".repeat(256*1024),"stream":true}),
        )
        .await,
        413,
    )
    .await;
    let permits = f
        .service
        .api
        .ask_slots
        .clone()
        .try_acquire_many_owned(f.service.api.ask_slots.available_permits() as u32)
        .unwrap();
    assert_json_error(
        ask(&f.url, secret, json!({"question":"hello","stream":true})).await,
        429,
    )
    .await;
    drop(permits);
    f.finish().await;
}

#[tokio::test]
async fn streaming_model_failure_and_revoked_key_end_with_error() {
    for revoked in [false, true] {
        let f = Fixture::new().await;
        let key = f.key("stream").await;
        let listener = prepare_answer(&f, false).await;
        let url = f.url.clone();
        let secret = key["key"].as_str().unwrap().to_owned();
        let request = tokio::spawn(async move {
            ask(&url, &secret, json!({"question":"wait","stream":true})).await
        });
        let (mut model, _) = next_request(&listener).await;
        let events = Events::new(request.await.unwrap());
        if revoked {
            f.service
                .api
                .manage(
                    ApiAction::RevokeKey {
                        id: key["id"].as_str().unwrap().into(),
                    },
                    &f.service,
                )
                .await
                .unwrap();
        } else {
            // A provider error after the stream headers have been sent.
            model
                .write_all(b"HTTP/1.1 400 Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
        }
        let events = tokio::time::timeout(Duration::from_secs(5), events.all())
            .await
            .unwrap();
        let (name, error) = events.last().unwrap();
        assert_eq!(name, "error");
        assert_eq!(error["status"], if revoked { 503 } else { 502 });
        assert!(!events.iter().any(|(name, _)| name == "done"));
        if revoked {
            let mut byte = [0];
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(5), model.read(&mut byte))
                    .await
                    .unwrap()
                    .unwrap(),
                0
            );
        }
        f.finish().await;
    }
}

async fn assert_json_error(response: reqwest::Response, status: u16) {
    assert_eq!(response.status(), status);
    assert!(response.headers()["content-type"]
        .to_str()
        .unwrap()
        .starts_with("application/json"));
    assert!(response.json::<Value>().await.unwrap()["error"]["code"].is_string());
}
