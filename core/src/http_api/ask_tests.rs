use super::*;

async fn prepare_answer(fixture: &Fixture, external: bool) -> TcpListener {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let mut settings = fixture.service.store.settings().unwrap();
    settings.answer.url = format!("{origin}/v1");
    settings.answer.model = "fixture-answer".into();
    settings.answer.models = vec![settings.answer.model.clone()];
    settings.timeout_secs = 600;
    if external {
        let server = crate::types::McpServer {
            id: "private-tool".into(),
            name: "Private tool".into(),
            transport: "http".into(),
            url: format!("{origin}/mcp"),
            require_confirmation: true,
            ..Default::default()
        };
        settings
            .model_profiles
            .entry(settings.answer.model.clone())
            .or_default()
            .mcp_servers
            .push(server.id.clone());
        settings.mcp_servers.push(server);
    }
    fixture.service.store.save_settings(&settings).unwrap();
    crate::models::save_secret(&fixture.service.data_dir, "answer", "fixture-only").unwrap();
    listener
}

async fn next_request(listener: &TcpListener) -> (tokio::net::TcpStream, Value) {
    let (mut stream, _) = listener.accept().await.unwrap();
    let mut data = vec![];
    let mut buf = [0; 4096];
    loop {
        let n = stream.read(&mut buf).await.unwrap();
        assert_ne!(n, 0);
        data.extend_from_slice(&buf[..n]);
        if let Some(end) = data.windows(4).position(|p| p == b"\r\n\r\n") {
            let headers = String::from_utf8_lossy(&data[..end]).to_ascii_lowercase();
            assert!(headers.starts_with("post /v1/chat/completions "));
            let length: usize = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length: "))
                .unwrap()
                .parse()
                .unwrap();
            if data.len() >= end + 4 + length {
                let body = serde_json::from_slice(&data[end + 4..end + 4 + length]).unwrap();
                return (stream, body);
            }
        }
    }
}

async fn send_delta(mut stream: tokio::net::TcpStream, delta: Value) {
    let body = format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({"choices":[{"delta":delta}]}),
        json!({"choices":[],"usage":{"prompt_tokens":42,"completion_tokens":7}})
    );
    stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()).as_bytes()).await.unwrap();
}

fn call_tool(index: usize, name: &str, args: Value) -> Value {
    json!({"index":index,"id": format!("call-{index}"),"type":"function",
        "function":{"name":name,"arguments":args.to_string()}})
}

async fn ask(url: &str, key: &str, input: Value) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("{url}/v1/ask"))
        .bearer_auth(key)
        .json(&input)
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn native_ask_auth_citations_history_and_exact_scope_for_all_knowledge_tools() {
    let f = Fixture::new().await;
    assert_eq!(
        ask(&f.url, "", json!({"question":"hello"})).await.status(),
        401
    );
    let key = scoped_key(&f, json!([f.a])).await;
    let secret = key["key"].as_str().unwrap();
    let health = f.get("/v1/ask", secret).await;
    assert_eq!(health.status(), 200);
    assert_eq!(
        health.json::<Value>().await.unwrap()["sag_version"],
        sag_protocol::BUILD_VERSION
    );
    let (_decision_rx, decision) = f.model(false).await;
    let answer = prepare_answer(&f, false).await;
    let allowed = f.a.join("sub/two.md");
    let denied_file = f.b.join("three.md");
    let outside_dir = f.b.clone();
    let same_key_outside_file = f.a.join("one.md");
    let expected = allowed.clone();
    let model = tokio::spawn(async move {
        let (stream, first) = next_request(&answer).await;
        send_delta(
            stream,
            json!({"tool_calls":[
                call_tool(0, "sag2_search", json!({"query":"deploymarker"})),
                call_tool(1, "sag2_read", json!({"path":denied_file})),
                call_tool(2, "sag2_list", json!({"path":outside_dir})),
                call_tool(3, "sag2_grep", json!({"path":denied_file,"query":"deploymarker"})),
                call_tool(4, "sag2_read", json!({"path":expected})),
                call_tool(5, "sag2_list", json!({})),
                call_tool(6, "sag2_grep", json!({"query":"deploymarker"})),
                call_tool(7, "sag2_read", json!({"path":same_key_outside_file})),
            ]}),
        )
        .await;
        let (stream, second) = next_request(&answer).await;
        send_delta(stream, json!({"content":"阅读命中的原文 [1]。"})).await;
        (first, second)
    });
    let response = ask(&f.url, secret, json!({"question":"What about the next step?",
        "scope":[f.a.join("sub")],
        "history":[{"role":"user","content":"previous-question-unique"},{"role":"assistant","content":"previous-answer-unique"}]})).await;
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["answer"], "阅读命中的原文 [1]。");
    assert_eq!(body["model"], "fixture-answer");
    assert_eq!(body["usage"]["total_tokens"], 98);
    assert_eq!(body["citations"][0]["n"], 1);
    assert!(body["citations"][0]["excerpt"]
        .as_str()
        .unwrap()
        .contains("nested steps"));
    assert!(body["citations"]
        .as_array()
        .unwrap()
        .iter()
        .all(|citation| { Path::new(citation["path"].as_str().unwrap()) == allowed }));
    let (first, second) = model.await.unwrap();
    let first = first["messages"].to_string();
    assert!(first.contains("previous-question-unique") && first.contains("previous-answer-unique"));
    let replies: Vec<_> = second["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "tool")
        .map(|message| message["content"].as_str().unwrap())
        .collect();
    assert_eq!(replies.len(), 8);
    assert!(
        replies[0].contains("nested steps"),
        "search tool reply: {}",
        replies[0]
    );
    // The native agent may send only the source ID for text already seen this turn.
    let read: Value = serde_json::from_str(replies[4]).unwrap();
    assert_eq!(Path::new(read["path"].as_str().unwrap()), allowed);
    assert!(read["sources"][0]["source_id"].as_u64().is_some());
    for reply in &replies[1..=3] {
        assert!(reply.contains("该路径不在 API Key 允许的索引范围内"));
    }
    for reply in &replies {
        assert!(
            !reply.contains("other steps")
                && !reply.contains("three.md")
                && !reply.contains("release steps")
        );
    }
    assert!(replies[7].contains("该路径不在 API Key 允许的索引范围内"));
    assert!(replies[5].contains("two.md"));
    let grep: Value = serde_json::from_str(replies[6]).unwrap();
    assert_eq!(
        Path::new(grep["matches"][0]["path"].as_str().unwrap()),
        allowed
    );
    assert!(grep["matches"][0]["source_id"].as_u64().is_some());
    let decision_requests = f.model_requests.lock().unwrap();
    assert!(!decision_requests.is_empty());
    assert!(decision_requests
        .iter()
        .all(|request| !request.to_string().contains("other steps")));
    drop(decision_requests);
    assert!(f.service.store.conversations().unwrap().is_empty());
    decision.abort();
    f.finish().await;
}

#[tokio::test]
async fn native_ask_rejects_scope_containing_any_folder_outside_key() {
    let f = Fixture::new().await;
    let key = scoped_key(&f, json!([f.a])).await;
    let response = ask(
        &f.url,
        key["key"].as_str().unwrap(),
        json!({"question":"hello","scope":[f.a.join("sub"),f.b]}),
    )
    .await;
    assert_eq!(response.status(), 403);
    assert_eq!(
        response.json::<Value>().await.unwrap()["error"]["code"],
        "path_not_allowed"
    );
    f.finish().await;
}

#[tokio::test]
async fn native_ask_unrestricted_key_can_narrow_to_one_file() {
    let f = Fixture::new().await;
    let key = f.key("api").await;
    let selected = f.a.join("one.md");
    let answer = prepare_answer(&f, false).await;
    let model = tokio::spawn(async move {
        let (stream, _) = next_request(&answer).await;
        send_delta(
            stream,
            json!({"tool_calls": [
                call_tool(0, "sag2_list", json!({})),
            ]}),
        )
        .await;
        let (stream, second) = next_request(&answer).await;
        send_delta(stream, json!({"content":"列出所选文件。"})).await;
        second
    });
    let response = ask(
        &f.url,
        key["key"].as_str().unwrap(),
        json!({"question":"List the selected files","scope":[selected]}),
    )
    .await;
    assert_eq!(response.status(), 200);
    let second = model.await.unwrap();
    let result = second["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "tool")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(
        result.contains("one.md") && !result.contains("two.md") && !result.contains("three.md")
    );
    f.finish().await;
}

#[tokio::test]
async fn native_ask_unavailable_external_approval_tool_does_not_block() {
    let f = Fixture::new().await;
    let key = f.key("api").await;
    let answer = prepare_answer(&f, true).await;
    let model = tokio::spawn(async move {
        let (stream, first) = next_request(&answer).await;
        send_delta(
            stream,
            json!({"tool_calls":[call_tool(0, "mcp_0_0", json!({"text":"blocked"}))]}),
        )
        .await;
        let (stream, second) = next_request(&answer).await;
        send_delta(stream, json!({"content":"没有执行外部工具。"})).await;
        (first, second)
    });
    let response = tokio::time::timeout(
        Duration::from_secs(10),
        ask(
            &f.url,
            key["key"].as_str().unwrap(),
            json!({"question":"Use an external approval tool"}),
        ),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["answer"], "没有执行外部工具。");
    let (first, second) = model.await.unwrap();
    assert!(first["tools"]
        .as_array()
        .unwrap()
        .iter()
        .all(|tool| tool["function"]["name"]
            .as_str()
            .unwrap()
            .starts_with("sag2_")));
    assert!(second["messages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|message| message["role"] == "tool"
            && message["content"]
                .as_str()
                .unwrap()
                .contains("当前未启用或不存在")));
    f.finish().await;
}

#[tokio::test]
async fn native_ask_times_out_and_cancels_model() {
    let f = Fixture::new().await;
    let key = f.key("api").await["key"].as_str().unwrap().to_owned();
    let listener = prepare_answer(&f, false).await;
    let url = f.url.clone();
    let request =
        tokio::spawn(async move { ask(&url, &key, json!({"question":"take too long"})).await });
    let (mut model, _) = next_request(&listener).await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(121)).await;
    tokio::time::resume();
    let response = request.await.unwrap();
    assert_eq!(response.status(), 504);
    assert_eq!(
        response.json::<Value>().await.unwrap()["error"]["code"],
        "ask_timeout"
    );
    let mut buffer = [0; 1];
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), model.read(&mut buffer))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    assert!(f.service.store.conversations().unwrap().is_empty());
    f.finish().await;
}

#[tokio::test]
async fn native_ask_disconnected_client_cancels_model() {
    let f = Fixture::new().await;
    let key = f.key("api").await;
    let listener = prepare_answer(&f, false).await;
    let mut caller = tokio::net::TcpStream::connect(f.url.strip_prefix("http://").unwrap())
        .await
        .unwrap();
    let body = r#"{"question":"disconnect now"}"#;
    caller.write_all(format!("POST /v1/ask HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        key["key"].as_str().unwrap(), body.len()).as_bytes()).await.unwrap();
    let (mut model, _) = next_request(&listener).await;
    drop(caller);
    let mut buffer = [0; 1];
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), model.read(&mut buffer))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    assert!(f.service.store.conversations().unwrap().is_empty());
    f.finish().await;
}
