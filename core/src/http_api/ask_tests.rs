use super::*;

#[path = "ask_stream_tests.rs"]
mod stream_tests;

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

async fn report_tools(answer: TcpListener, calls: Vec<Value>) -> (Value, Vec<String>) {
    let (stream, first) = next_request(&answer).await;
    send_delta(stream, json!({"tool_calls":calls})).await;
    let (stream, second) = next_request(&answer).await;
    let replies: Vec<_> = second["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "tool")
        .map(|message| message["content"].as_str().unwrap().to_owned())
        .collect();
    let has_sources = replies.iter().any(|reply| {
        serde_json::from_str::<Value>(reply).is_ok_and(|reply| {
            reply["sources"]
                .as_array()
                .is_some_and(|items| !items.is_empty())
        })
    });
    let answer = if has_sources {
        "已检查资料 [1]。"
    } else {
        "已检查资料。"
    };
    send_delta(stream, json!({"content":answer})).await;
    (first, replies)
}

#[tokio::test]
async fn api_vision_scope_exports_canonical_directories_and_files() {
    use super::ask::ToolScope;

    fn path(path: &Path) -> String {
        let value = path.canonicalize().unwrap().to_str().unwrap().to_owned();
        value.strip_prefix(r"\\?\").unwrap_or(&value).into()
    }

    let f = Fixture::new().await;
    let store = &f.service.store;
    let grant = KeyScope::create(
        store,
        sag_protocol::ApiScope::Folders { paths: vec![f.a.to_str().unwrap().into()] },
    ).unwrap();
    let scope = |access, requested: Vec<String>| {
        ToolScope::new(access, store, &requested).unwrap().vision_paths(store).unwrap()
    };
    assert_eq!(scope(KeyScope::All, vec![]), None);
    assert_eq!(scope(grant.clone(), vec![]), Some(vec![path(&f.a)]));
    assert_eq!(
        scope(grant.clone(), vec![path(&f.a.join("sub")), path(&f.a.join("sub/two.md"))]),
        Some(vec![path(&f.a.join("sub"))]),
    );
    assert_eq!(
        scope(grant.clone(), vec![path(&f.a.join("sub/two.md"))]),
        Some(vec![path(&f.a.join("sub/two.md"))]),
    );
    let empty = f.a.join("no-indexed-files");
    std::fs::create_dir(&empty).unwrap();
    assert_eq!(scope(grant, vec![path(&empty)]), Some(vec![]));
    f.finish().await;
}

#[tokio::test]
async fn api_vision_allowlist_filters_tools_and_preserves_approval() {
    const ALLOWLIST: &str = " broken, :read_image, fake-vision:, Fake Vision: read_image , fake-vision:read_image ";
    const TEST: &str = "http_api::tests::ask_tests::api_vision_allowlist_filters_tools_and_preserves_approval";
    // Limit the process environment change to this test, even with parallel cargo tests.
    if std::env::var("SAG_API_MCP_TOOLS").as_deref() != Ok(ALLOWLIST) {
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env("SAG_API_MCP_TOOLS", ALLOWLIST)
            .output().unwrap();
        let output = String::from_utf8_lossy(&result.stdout);
        assert!(result.status.success() && output.contains("1 passed"), "{output}");
        return;
    }

    let f = Fixture::new().await;
    let key = scoped_key(&f, json!([f.a])).await;
    let key = key["key"].as_str().unwrap();
    for (require_confirmation, selected, vision_visible) in [
        (false, vec!["read_image", "echo"], true),
        (true, vec!["read_image", "echo"], true),
        (false, vec!["echo"], false),
    ] {
        let answer = prepare_answer(&f, false).await;
        let mut settings = f.service.store.settings().unwrap();
        let mut server = crate::mcp::tests::local_server();
        server.id = "fake-vision".into();
        server.name = "Fake Vision".into();
        server.require_confirmation = require_confirmation;
        server.args.push("--vision".into());
        let profile = settings.model_profiles.entry(settings.answer.model.clone()).or_default();
        profile.mcp_servers = vec![server.id.clone()];
        profile.mcp_tools.insert(
            server.id.clone(), selected.into_iter().map(str::to_owned).collect(),
        );
        let mut credentials = crate::types::McpCredentials::default();
        credentials.env.insert("QBKB_VISION_ALLOWED_DIRS".into(), "[\"wrong\"]".into());
        crate::models::save_mcp_credentials(&f.service.data_dir, &server.id, &credentials).unwrap();
        settings.mcp_servers = vec![server];
        f.service.store.save_settings(&settings).unwrap();

        let runner = tokio::spawn(async move {
            let (stream, first) = next_request(&answer).await;
            let external: Vec<_> = first["tools"].as_array().unwrap().iter()
                .filter_map(|tool| tool["function"]["name"].as_str())
                .filter(|name| name.starts_with("mcp_")).collect();
            if !vision_visible {
                assert!(external.is_empty());
                send_delta(stream, json!({"content":"ok"})).await;
                return None;
            }
            assert_eq!(external, ["mcp_0_2"]);
            send_delta(stream, json!({"tool_calls":[call_tool(
                0, external[0], json!({"article":"测试文章","figure":3}),
            )]})).await;
            let (stream, next) = next_request(&answer).await;
            let reply = next["messages"].as_array().unwrap().iter()
                .find(|message| message["role"] == "tool").unwrap()["content"]
                .as_str().unwrap().to_owned();
            send_delta(stream, json!({"content":"ok"})).await;
            Some(reply)
        });
        let response = ask(&f.url, key, json!({"question":"读图","scope":[f.a.join("sub")]})).await;
        assert_eq!(response.status(), StatusCode::OK);
        if let Some(reply) = runner.await.unwrap() {
            assert!(!reply.contains("wrong"));
            if require_confirmation {
                assert!(reply.contains("用户拒绝"));
            } else {
                assert!(reply.contains("sub"));
                assert!(!reply.contains("unrestricted"));
            }
        }
    }
    f.finish().await;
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
    let _unused_model = prepare_answer(&f, false).await;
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
async fn native_ask_empty_scope_preserves_key_and_directory_walking() {
    let f = Fixture::new().await;
    let key = scoped_key(&f, json!([f.a])).await;
    let calls = vec![
        call_tool(0, "sag2_list", json!({"recursive":false})),
        call_tool(1, "sag2_list", json!({"pattern":"sub/*.md"})),
        call_tool(2, "sag2_list", json!({"path":f.b})),
        call_tool(
            3,
            "sag2_grep",
            json!({"query":"deploymarker","pattern":"sub/*.md"}),
        ),
        call_tool(4, "sag2_grep", json!({"query":"deploymarker","path":f.b})),
        call_tool(5, "sag2_read", json!({"path":f.b.join("three.md")})),
        call_tool(6, "sag2_search", json!({"path":f.b,"query":"deploymarker"})),
        call_tool(7, "sag2_calculate", json!({"expression":"2+2"})),
    ];
    let model = tokio::spawn(report_tools(prepare_answer(&f, false).await, calls));
    let response = ask(
        &f.url,
        key["key"].as_str().unwrap(),
        json!({"question":"check files","scope":[]}),
    )
    .await;
    assert_eq!(response.status(), 200);
    let (first, replies) = model.await.unwrap();
    let tool_names: Vec<_> = first["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap())
        .collect();
    assert!(tool_names.contains(&"sag2_calculate") && tool_names.contains(&"sag2_getTime"));
    let shallow: Value = serde_json::from_str(&replies[0]).unwrap();
    let items = shallow["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert!(items.iter().any(|item| item["type"] == "directory"
        && Path::new(item["path"].as_str().unwrap()) == f.a.join("sub")));
    assert!(replies[0].contains("one.md") && !replies[0].contains("two.md"));
    assert!(replies[1].contains("two.md") && !replies[1].contains("one.md"));
    assert!(replies[3].contains("nested steps") && !replies[3].contains("release steps"));
    for index in [2, 4, 5, 6] {
        assert!(replies[index].contains("该路径不在 API Key 允许的索引范围内"));
    }
    assert!(replies
        .iter()
        .all(|reply| !reply.contains("three.md") && !reply.contains("other steps")));
    f.finish().await;
}

#[tokio::test]
async fn native_ask_scope_resolves_parent_and_case_without_widening() {
    let f = Fixture::new().await;
    let key = scoped_key(&f, json!([f.a.join("sub")])).await;
    let secret = key["key"].as_str().unwrap();
    let listener = prepare_answer(&f, false).await;
    // Clients send ordinary paths. Windows verbatim paths (\\?\) would keep `..`,
    // `/` and case literally, so the fixture root is converted first.
    let plain = PathBuf::from(
        f.a.to_str()
            .unwrap()
            .strip_prefix(r"\\?\")
            .unwrap_or(f.a.to_str().unwrap()),
    );
    let outside = plain.join("sub/../one.md");
    assert!(std::fs::metadata(&outside).is_ok());
    assert_eq!(
        ask(
            &f.url,
            secret,
            json!({"question":"escape","scope":[outside]})
        )
        .await
        .status(),
        403
    );
    let cased = plain.join("SUB/TWO.MD");
    let normalized_inside = plain.join("sub/../sub/two.md");
    assert!(std::fs::metadata(&normalized_inside).is_ok());
    let model = tokio::spawn(async move {
        loop {
            let (stream, _) = next_request(&listener).await;
            send_delta(stream, json!({"content":"已检查。"})).await;
        }
    });
    // A redundant `..` inside the grant must always resolve. Case variants depend
    // on the filesystem, which is probed directly rather than through SAG.
    let case_insensitive = std::fs::metadata(&cased).is_ok();
    for (path, accepted) in [(normalized_inside, true), (cased, case_insensitive)] {
        let status = ask(
            &f.url,
            secret,
            json!({"question":"verify path","scope":[path]}),
        )
        .await
        .status();
        assert_eq!(status, if accepted { 200 } else { 403 });
    }
    model.abort();
    f.finish().await;
}

#[tokio::test]
async fn native_ask_scope_rejects_links_to_other_roots_when_supported() {
    let f = Fixture::new().await;
    let key = scoped_key(&f, json!([f.a])).await;
    let target = f.b.join("three.md");
    let link = f.a.join("alias.md");
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(&target, &link);
    #[cfg(windows)]
    let linked = std::os::windows::fs::symlink_file(&target, &link);
    if cfg!(windows)
        && linked
            .as_ref()
            .is_err_and(|error| error.raw_os_error() == Some(1314))
    {
        eprintln!("Windows file symlink case skipped: process lacks symlink privilege");
    } else {
        linked.unwrap();
        let _unused_model = prepare_answer(&f, false).await;
        let response = ask(
            &f.url,
            key["key"].as_str().unwrap(),
            json!({"question":"escape","scope":[link]}),
        )
        .await;
        assert_eq!(response.status(), 403);
    }
    // Directory junctions need no privilege, so Windows always covers a directory link.
    #[cfg(windows)]
    {
        let junction = f.a.join("alias-dir");
        let created = std::process::Command::new("cmd")
            .args(["/D", "/C", "mklink", "/J"])
            .arg(&junction)
            .arg(&f.b)
            .output()
            .unwrap();
        assert!(created.status.success(), "{created:?}");
        let _unused_model = prepare_answer(&f, false).await;
        let response = ask(
            &f.url,
            key["key"].as_str().unwrap(),
            json!({"question":"escape","scope":[junction]}),
        )
        .await;
        assert_eq!(response.status(), 403);
    }
    f.finish().await;
}

#[tokio::test]
async fn native_ask_scope_can_select_a_conversion_by_original_file() {
    let f = Fixture::new().await;
    let original = f.a.join("sub/scan.rtf");
    std::fs::write(&original, br"{\rtf1\ansi convertedgrantneedle}").unwrap();
    f.service.store.scan(f.a.to_str().unwrap(), |_| {}).unwrap();
    let key = scoped_key(&f, json!([f.a.join("sub")])).await;
    let calls = vec![call_tool(0, "sag2_read", json!({"path":original}))];
    let model = tokio::spawn(report_tools(prepare_answer(&f, false).await, calls));
    let response = ask(
        &f.url,
        key["key"].as_str().unwrap(),
        json!({"question":"read conversion","scope":[original]}),
    )
    .await;
    assert_eq!(response.status(), 200);
    let (_, replies) = model.await.unwrap();
    assert!(replies[0].contains("convertedgrantneedle") && !replies[0].contains("nested steps"));
    f.finish().await;
}

fn xlsx(cell: &str) -> Vec<u8> {
    use std::io::Write;
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default();
    let parts = [
        ("[Content_Types].xml", r#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/><Override PartName="/xl/sharedStrings.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sharedStrings+xml"/></Types>"#.to_owned()),
        ("_rels/.rels", r#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#.to_owned()),
        ("xl/workbook.xml", r#"<?xml version="1.0" encoding="UTF-8"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Sheet1" sheetId="1" r:id="rId1"/></sheets></workbook>"#.to_owned()),
        ("xl/_rels/workbook.xml.rels", r#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings" Target="sharedStrings.xml"/></Relationships>"#.to_owned()),
        ("xl/sharedStrings.xml", format!(r#"<?xml version="1.0" encoding="UTF-8"?><sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="1" uniqueCount="1"><si><t>{cell}</t></si></sst>"#)),
        ("xl/worksheets/sheet1.xml", r#"<?xml version="1.0" encoding="UTF-8"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"><c r="A1" t="s"><v>0</v></c></row></sheetData></worksheet>"#.to_owned()),
    ];
    for (name, body) in parts {
        zip.start_file(name, options).unwrap();
        zip.write_all(body.as_bytes()).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

fn output_for(f: &Fixture, source: &Path) -> PathBuf {
    let file = f
        .service
        .store
        .files()
        .unwrap()
        .into_iter()
        .find(|file| file.source_path.as_deref().map(Path::new) == Some(source))
        .unwrap_or_else(|| panic!("{} was not converted", source.display()));
    PathBuf::from(file.path)
}

fn tool_json(reply: &str) -> Value {
    serde_json::from_str(reply).unwrap_or_else(|_| panic!("tool failed: {reply}"))
}

#[tokio::test]
async fn native_ask_grep_reads_converted_tables_by_source_or_output_path() {
    let f = Fixture::new().await;
    let csv = f.a.join("sub").join("table.csv");
    let workbook = f.a.join("sub").join("book.xlsx");
    let denied = f.b.join("other.csv");
    std::fs::write(&csv, "name,value\ncsvtableneedle,1\n").unwrap();
    std::fs::write(&workbook, xlsx("xlsxtableneedle")).unwrap();
    std::fs::write(&denied, "name,value\ncsvtableneedle,denied\n").unwrap();
    for root in [&f.a, &f.b] {
        f.service
            .store
            .scan(root.to_str().unwrap(), |_| {})
            .unwrap();
    }
    let (csv_output, workbook_output, denied_output) = (
        output_for(&f, &csv),
        output_for(&f, &workbook),
        output_for(&f, &denied),
    );
    let key = scoped_key(&f, json!([f.a.join("sub")])).await;
    let calls = vec![
        call_tool(0, "sag2_grep", json!({"query":"csvtableneedle"})),
        call_tool(
            1,
            "sag2_grep",
            json!({"query":"xlsxtableneedle","pattern":"*.xlsx"}),
        ),
        call_tool(2, "sag2_grep", json!({"query":"csvtableneedle","path":csv})),
        call_tool(
            3,
            "sag2_grep",
            json!({"query":"csvtableneedle","path":csv_output}),
        ),
        call_tool(
            4,
            "sag2_grep",
            json!({"query":"csvtableneedle","path":denied_output}),
        ),
        call_tool(5, "sag2_read", json!({"path":denied_output})),
        call_tool(6, "sag2_list", json!({"pattern":"*.csv"})),
        call_tool(
            7,
            "sag2_grep",
            json!({"query":"xlsxtableneedle","pattern":"*.csv"}),
        ),
    ];
    let model = tokio::spawn(report_tools(prepare_answer(&f, false).await, calls));
    let response = ask(
        &f.url,
        key["key"].as_str().unwrap(),
        json!({"question":"find tables"}),
    )
    .await;
    assert_eq!(response.status(), 200);
    let (_, replies) = model.await.unwrap();
    let matched = |index: usize| -> Vec<PathBuf> {
        tool_json(&replies[index])["matches"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| PathBuf::from(item["path"].as_str().unwrap()))
            .collect()
    };
    assert_eq!(matched(0), vec![csv_output.clone()]);
    assert_eq!(matched(1), vec![workbook_output]);
    assert_eq!(matched(2), vec![csv_output.clone()]);
    assert_eq!(matched(3), vec![csv_output]);
    for index in [4, 5] {
        assert!(
            replies[index].contains("该路径不在 API Key 允许的索引范围内"),
            "{}",
            replies[index]
        );
    }
    let listed: Vec<_> = tool_json(&replies[6])["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| PathBuf::from(item["path"].as_str().unwrap()))
        .collect();
    assert_eq!(listed, vec![csv]);
    assert!(matched(7).is_empty());
    assert!(replies.iter().all(|reply| !reply.contains("denied")));
    f.finish().await;
}

#[tokio::test]
async fn native_ask_restricted_walk_skips_unrelated_entries_and_ignore_rules() {
    let f = Fixture::new().await;
    // Broken rules and unindexed entries appear only after indexing.
    for directory in [f.a.clone(), f.a.join("sub")] {
        std::fs::write(
            directory.join(".gitignore"),
            "secretruletext{a,b\nsecretruletext[z-a]\n",
        )
        .unwrap();
    }
    let mut matcher = crate::ignore_rules::matcher(&f.a);
    assert!(
        crate::ignore_rules::is_ignored(&mut matcher, &f.a.join("sub").join("two.md"), false)
            .is_err(),
        "the fixture rule must be one the native walk cannot parse"
    );
    std::fs::create_dir_all(f.a.join("sub").join("unindexeddir").join("deeper")).unwrap();
    std::fs::create_dir_all(f.a.join("sub").join("emptydir")).unwrap();
    std::fs::write(
        f.a.join("sub")
            .join("unindexeddir")
            .join("deeper")
            .join("hiddenneedle.bin"),
        b"\0",
    )
    .unwrap();
    std::fs::write(f.a.join("sub").join("unindexedfile.bin"), b"\0").unwrap();
    let key = scoped_key(&f, json!([f.a])).await;
    let (_decision_rx, decision) = f.model(false).await;
    let calls = vec![
        call_tool(0, "sag2_list", json!({})),
        call_tool(
            1,
            "sag2_list",
            json!({"path":f.a.join("sub"),"recursive":false}),
        ),
        call_tool(2, "sag2_grep", json!({"query":"steps"})),
        call_tool(3, "sag2_search", json!({"query":"deploymarker"})),
        call_tool(
            4,
            "sag2_list",
            json!({"path":f.a.join("sub").join("emptydir")}),
        ),
    ];
    let model = tokio::spawn(report_tools(prepare_answer(&f, false).await, calls));
    let response = ask(
        &f.url,
        key["key"].as_str().unwrap(),
        json!({"question":"walk files"}),
    )
    .await;
    assert_eq!(response.status(), 200);
    let (_, replies) = model.await.unwrap();
    for reply in &replies {
        for leaked in [
            "secretruletext",
            "gitignore",
            "unindexed",
            "hiddenneedle",
            "emptydir",
        ] {
            assert!(!reply.contains(leaked), "{leaked} leaked: {reply}");
        }
    }
    let paths = |index: usize| -> Vec<PathBuf> {
        tool_json(&replies[index])["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| PathBuf::from(item["path"].as_str().unwrap()))
            .collect()
    };
    assert_eq!(
        paths(0),
        vec![
            f.a.join("one.md"),
            f.a.join("sub"),
            f.a.join("sub").join("two.md")
        ]
    );
    assert_eq!(paths(1), vec![f.a.join("sub").join("two.md")]);
    let grep = tool_json(&replies[2]);
    assert_eq!(grep["matches"].as_array().unwrap().len(), 2);
    let search = tool_json(&replies[3]);
    assert!(
        search.to_string().contains("release steps") && !search.to_string().contains("other steps"),
        "{search}"
    );
    // A granted directory without indexed files lists nothing.
    assert_eq!(tool_json(&replies[4])["items"], json!([]));
    decision.abort();
    f.finish().await;
}

fn listed(reply: &str) -> Vec<(PathBuf, String)> {
    tool_json(reply)["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            (
                PathBuf::from(item["path"].as_str().unwrap()),
                item["type"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

#[tokio::test]
async fn native_ask_directory_replaced_by_file_during_request_is_not_listed_or_read() {
    let f = Fixture::new().await;
    let folder = f.a.join("notes.md");
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(folder.join("inner.md"), "# Inner\n\ninnerneedle text\n").unwrap();
    f.service.store.scan(f.a.to_str().unwrap(), |_| {}).unwrap();
    let key = scoped_key(&f, json!([f.a])).await;
    let answer = prepare_answer(&f, false).await;
    let replaced = folder.clone();
    let model = tokio::spawn(async move {
        let (stream, _) = next_request(&answer).await;
        // The exact scope already exists; now the synthesized ancestor becomes a file.
        std::fs::remove_dir_all(&replaced).unwrap();
        std::fs::write(&replaced, "replacementsecret innerneedle\n").unwrap();
        let calls = [
            call_tool(0, "sag2_list", json!({})),
            call_tool(1, "sag2_grep", json!({"query":"innerneedle"})),
            call_tool(2, "sag2_grep", json!({"query":"replacementsecret"})),
            call_tool(3, "sag2_list", json!({"recursive":false})),
        ];
        send_delta(stream, json!({ "tool_calls": calls })).await;
        let (stream, second) = next_request(&answer).await;
        send_delta(stream, json!({"content":"已检查。"})).await;
        second["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["role"] == "tool")
            .map(|message| message["content"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    });
    let response = ask(
        &f.url,
        key["key"].as_str().unwrap(),
        json!({"question":"list notes"}),
    )
    .await;
    assert_eq!(response.status(), 200);
    let replies = model.await.unwrap();
    // grep echoes its query, so look for the replacement file's content, not the word.
    for reply in &replies {
        assert!(!reply.contains("replacementsecret innerneedle"), "{reply}");
        assert!(!reply.contains("notes.md"), "{reply}");
    }
    for index in [0, 3] {
        assert!(listed(&replies[index])
            .iter()
            .all(|(path, _)| !path.starts_with(&folder)));
    }
    assert!(listed(&replies[0]).contains(&(f.a.join("one.md"), "file".into())));
    for index in [1, 2] {
        assert_eq!(tool_json(&replies[index])["matches"], json!([]));
    }
    f.finish().await;
}

#[tokio::test]
async fn native_ask_follows_valid_ignore_rules_after_index_and_reindex() {
    let f = Fixture::new().await;
    std::fs::write(f.a.join(".gitignore"), "skipped.md\n").unwrap();
    std::fs::write(f.a.join("skipped.md"), "# Skipped\n\nignoredneedle\n").unwrap();
    std::fs::write(f.a.join("kept.md"), "# Kept\n\nkeptneedle\n").unwrap();
    f.service.store.scan(f.a.to_str().unwrap(), |_| {}).unwrap();
    let key = scoped_key(&f, json!([f.a])).await;
    let secret = key["key"].as_str().unwrap().to_owned();
    let tools = || {
        vec![
            call_tool(0, "sag2_list", json!({"recursive":false})),
            call_tool(1, "sag2_grep", json!({"query":"needle"})),
        ]
    };
    let model = tokio::spawn(report_tools(prepare_answer(&f, false).await, tools()));
    assert_eq!(
        ask(&f.url, &secret, json!({"question":"before"}))
            .await
            .status(),
        200
    );
    let (_, before) = model.await.unwrap();
    let names = |reply: &str| -> Vec<String> {
        listed(reply)
            .into_iter()
            .map(|(path, _)| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect()
    };
    assert!(names(&before[0]).contains(&"kept.md".to_owned()));
    assert!(!names(&before[0]).contains(&"skipped.md".to_owned()));
    assert!(before[1].contains("keptneedle") && !before[1].contains("ignoredneedle"));

    // A rule added later applies to requests made after the reindex.
    std::fs::write(f.a.join(".gitignore"), "skipped.md\nkept.md\n").unwrap();
    f.service.store.scan(f.a.to_str().unwrap(), |_| {}).unwrap();
    let model = tokio::spawn(report_tools(prepare_answer(&f, false).await, tools()));
    assert_eq!(
        ask(&f.url, &secret, json!({"question":"after"}))
            .await
            .status(),
        200
    );
    let (_, after) = model.await.unwrap();
    assert!(!names(&after[0]).contains(&"kept.md".to_owned()));
    assert!(names(&after[0]).contains(&"one.md".to_owned()));
    assert!(!after[1].contains("keptneedle") && !after[1].contains("ignoredneedle"));
    f.finish().await;
}

#[tokio::test]
async fn native_ask_releases_its_slot_after_a_real_request() {
    let f = Fixture::new().await;
    let key = f.key("api").await;
    let secret = key["key"].as_str().unwrap().to_owned();
    let slots = f.service.api.ask_slots.clone();
    let others = slots
        .clone()
        .try_acquire_many_owned(slots.available_permits() as u32 - 1)
        .unwrap();
    let listener = prepare_answer(&f, false).await;
    let (arrived_tx, arrived) = tokio::sync::oneshot::channel();
    let (release, release_rx) = tokio::sync::oneshot::channel::<()>();
    let model = tokio::spawn(async move {
        let (stream, _) = next_request(&listener).await;
        arrived_tx.send(()).unwrap();
        release_rx.await.unwrap();
        send_delta(stream, json!({"content":"第一次"})).await;
        let (stream, _) = next_request(&listener).await;
        send_delta(stream, json!({"content":"第二次"})).await;
    });
    let url = f.url.clone();
    let first_secret = secret.clone();
    let first =
        tokio::spawn(async move { ask(&url, &first_secret, json!({"question":"first"})).await });
    arrived.await.unwrap();
    assert_eq!(
        ask(&f.url, &secret, json!({"question":"busy"}))
            .await
            .status(),
        429
    );
    release.send(()).unwrap();
    assert_eq!(first.await.unwrap().status(), 200);
    let next = ask(&f.url, &secret, json!({"question":"again"})).await;
    assert_eq!(next.status(), 200);
    assert_eq!(next.json::<Value>().await.unwrap()["answer"], "第二次");
    model.await.unwrap();
    drop(others);
    f.finish().await;
}

#[tokio::test]
async fn native_ask_validates_limits_and_configuration_before_concurrency() {
    let f = Fixture::new().await;
    let key = f.key("api").await;
    let secret = key["key"].as_str().unwrap();
    let slots = f.service.api.ask_slots.clone();
    let blocked = slots
        .clone()
        .try_acquire_many_owned(slots.available_permits() as u32)
        .unwrap();
    let user = json!({"role":"user","content":"previous"});
    let answer = json!({"role":"assistant","content":"reply"});
    let excess_history: Vec<_> = (0..11)
        .flat_map(|_| [user.clone(), answer.clone()])
        .collect();
    let valid_scope = vec![f.a.clone(); 101];
    for input in [
        json!({"question":"x".repeat(2001)}),
        json!({"question":"  "}),
        json!({"question":"check","history":[user]}),
        json!({"question":"check","history":excess_history}),
        json!({"question":"check","history":[{"role":"user","content":"x".repeat(2001)},answer]}),
        json!({"question":"check","history":[user,{"role":"assistant","content":"x".repeat(12001)}]}),
        json!({"question":"check","scope":valid_scope}),
    ] {
        assert_eq!(ask(&f.url, secret, input).await.status(), 400);
    }
    assert_eq!(
        ask(&f.url, secret, json!({"question":"x".repeat(256 * 1024)}))
            .await
            .status(),
        413
    );
    let missing = ask(&f.url, secret, json!({"question":"check"})).await;
    assert_eq!(missing.status(), 409);
    assert_eq!(
        missing.json::<Value>().await.unwrap()["error"]["code"],
        "answer_not_configured"
    );

    let _unused_model = prepare_answer(&f, false).await;
    for enabled in [false, true] {
        let mut settings = f.service.store.settings().unwrap();
        let profile = settings
            .model_profiles
            .entry(settings.answer.model.clone())
            .or_default();
        profile.sag2_enabled = enabled;
        profile.mcp_tools.insert(
            crate::sag_mcp::ID.into(),
            vec!["getTime".into(), "calculate".into()],
        );
        f.service.store.save_settings(&settings).unwrap();
        let response = ask(&f.url, secret, json!({"question":"check"})).await;
        assert_eq!(response.status(), 409);
        assert_eq!(
            response.json::<Value>().await.unwrap()["error"]["code"],
            "knowledge_tools_not_configured"
        );
    }
    let _enabled_model = prepare_answer(&f, false).await;
    let mut settings = f.service.store.settings().unwrap();
    settings.model_profiles.remove(&settings.answer.model);
    f.service.store.save_settings(&settings).unwrap();
    let busy = ask(&f.url, secret, json!({"question":"check"})).await;
    assert_eq!(busy.status(), 429);
    assert_eq!(
        busy.json::<Value>().await.unwrap()["error"]["code"],
        "ask_busy"
    );
    let search = f
        .search(secret, json!({"query":"deploymarker","mode":"fast"}))
        .await;
    assert_eq!(search.status(), 200);
    assert_eq!(
        search.json::<Value>().await.unwrap()["results"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    drop(blocked);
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

fn sag_tools(f: &Fixture, api_scope: Option<super::ask::ToolScope>) -> crate::sag_mcp::SagTools {
    crate::sag_mcp::SagTools {
        store: f.service.store.clone(),
        http: f.service.model_http(),
        data_dir: f.service.data_dir.clone(),
        settings: f.service.store.settings().unwrap(),
        scope: vec![],
        references: vec![],
        enabled: crate::sag_mcp::NAMES
            .iter()
            .map(|name| (*name).into())
            .collect(),
        api_scope,
        cancel: CancellationToken::new(),
        progress: Arc::new(|_, _| {}),
    }
}

async fn run_tool(
    tools: &crate::sag_mcp::SagTools,
    name: &str,
    args: Value,
) -> (Value, usize, Duration) {
    let started = std::time::Instant::now();
    let output = tools.execute(name, args).await.unwrap();
    let elapsed = started.elapsed();
    let value = serde_json::to_value(output).unwrap();
    // The native agent sends this structured value to the model.
    let bytes = value.to_string().len();
    (value, bytes, elapsed)
}

#[tokio::test]
async fn native_and_api_tools_return_the_same_pages_for_a_large_library() {
    compare_large_library(false).await;
}

#[tokio::test]
#[ignore = "opt-in performance measurement; run with --ignored --nocapture"]
async fn measure_native_and_api_tools_for_a_large_library() {
    compare_large_library(true).await;
}

async fn compare_large_library(record_timings: bool) {
    let f = Fixture::new().await;
    for folder in 0..21 {
        let directory = f.a.join(format!("library-{folder:02}"));
        std::fs::create_dir(&directory).unwrap();
        for file in 0..100 {
            std::fs::write(
                directory.join(format!("note-{file:03}.md")),
                format!("# Note {folder}-{file}\n\nlargelibraryneedle {folder} {file}\n"),
            )
            .unwrap();
        }
    }
    f.service.store.scan(f.a.to_str().unwrap(), |_| {}).unwrap();
    // A Key granting every root sees the same files as the unscoped native tools.
    let key = scoped_key(&f, json!([f.a, f.b])).await;
    let access = f
        .service
        .api
        .config
        .lock()
        .unwrap()
        .keys
        .iter()
        .find(|item| item.id == key["id"].as_str().unwrap())
        .unwrap()
        .scope
        .clone();
    let store = f.service.store.clone();
    let started = std::time::Instant::now();
    let scope =
        tokio::task::spawn_blocking(move || super::ask::ToolScope::new(access, &store, &[]))
            .await
            .unwrap()
            .unwrap_or_else(|error| panic!("{}", error.message));
    let setup = started.elapsed();
    let native = sag_tools(&f, None);
    let api = sag_tools(&f, Some(scope));
    let calls = [
        ("list", json!({})),
        ("list", json!({"recursive":false})),
        ("list", json!({"pattern":"library-1*/note-05*.md"})),
        ("list", json!({"offset":1990,"length":20})),
        ("grep", json!({"query":"largelibraryneedle 20 99"})),
        (
            "grep",
            json!({"query":"largelibraryneedle","pattern":"library-03/*.md"}),
        ),
    ];
    if record_timings {
        eprintln!("ToolScope::new {} ms", setup.as_millis());
    }
    for (name, args) in calls {
        let (expected, native_bytes, native_time) = run_tool(&native, name, args.clone()).await;
        let (actual, api_bytes, api_time) = run_tool(&api, name, args.clone()).await;
        let field = if name == "list" { "items" } else { "matches" };
        if record_timings {
            let count = |value: &Value| value["data"][field].as_array().unwrap().len();
            eprintln!(
                "{name} {args}: native {} items {native_bytes} B {} ms | api {} items {api_bytes} B {} ms",
                count(&expected),
                native_time.as_millis(),
                count(&actual),
                api_time.as_millis()
            );
        }
        assert_eq!(
            actual["data"][field], expected["data"][field],
            "{name} {args}"
        );
        for pagination in ["offset", "has_more", "next_offset"] {
            assert_eq!(
                actual["data"][pagination], expected["data"][pagination],
                "{name} {args}: {pagination}"
            );
        }
        assert_eq!(api_bytes, native_bytes, "{name} {args}");
    }
    f.finish().await;
}
