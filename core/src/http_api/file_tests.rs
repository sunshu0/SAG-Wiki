use super::*;
use serde_json::json;
use std::fs;
use std::net::TcpListener;

struct Fixture {
    _dir: tempfile::TempDir,
    service: Arc<Service>,
    url: String,
    a: PathBuf,
    b: PathBuf,
    key: String,
    global: String,
}

impl Fixture {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        let data = dir.path().join("data");
        for path in [&a, &b, &data] {
            fs::create_dir(path).unwrap();
        }
        let a = a.canonicalize().unwrap();
        let b = b.canonicalize().unwrap();
        fs::write(a.join("one.md"), "\u{feff}标题\r\n\r\n第三行\n最后一行").unwrap();
        fs::write(a.join("empty.md"), "").unwrap();
        fs::write(a.join("table.csv"), "name,value\nconvertedneedle,1\n").unwrap();
        fs::write(b.join("private.md"), "private text").unwrap();
        let service = Service::open(data).unwrap();
        for root in [&a, &b] {
            let indexed = service.store.add_root(root).unwrap();
            service.store.scan(&indexed, |_| {}).unwrap();
        }
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        service
            .api
            .manage(
                sag_protocol::ApiAction::Start {
                    host: Some("127.0.0.1".into()),
                    port: Some(port),
                },
                &service,
            )
            .await
            .unwrap();
        let scoped = serde_json::from_value(json!({
            "action": "create_scoped_key", "name": "reader", "paths": [a]
        }))
        .unwrap();
        let key = service.api.manage(scoped, &service).await.unwrap()["key"]
            .as_str()
            .unwrap()
            .to_owned();
        let global = service
            .api
            .manage(
                sag_protocol::ApiAction::CreateKey { name: "all".into() },
                &service,
            )
            .await
            .unwrap()["key"]
            .as_str()
            .unwrap()
            .to_owned();
        Self {
            _dir: dir,
            service,
            url: format!("http://127.0.0.1:{port}/v1/file"),
            a,
            b,
            key,
            global,
        }
    }

    async fn request(&self, key: &str, input: Value) -> reqwest::Response {
        reqwest::Client::new()
            .post(&self.url)
            .bearer_auth(key)
            .json(&input)
            .send()
            .await
            .unwrap()
    }

    async fn read(&self, input: Value) -> Value {
        let response = self.request(&self.key, input).await;
        assert_eq!(response.status(), 200);
        response.json().await.unwrap()
    }
}

#[tokio::test]
async fn file_reads_indexed_utf8_with_exact_line_numbers() {
    let f = Fixture::new().await;
    let path = f.a.join("one.md");
    let first = f.read(json!({"path":path,"max_lines":2})).await;
    assert_eq!(
        first,
        json!({
            "path":path, "title":"one.md", "converted":false, "start_line":1,
            "end_line":2, "total_lines":4, "has_more":true, "next_start_line":3,
            "truncated_by_bytes":false, "lines":["标题",""]
        })
    );
    let next = f.read(json!({"path":path,"start_line":3})).await;
    assert_eq!(next["lines"], json!(["第三行", "最后一行"]));
    assert_eq!(next["has_more"], false);
    assert_eq!(next["next_start_line"], Value::Null);
    for (path, start_line, count) in [(f.a.join("empty.md"), 1, 0), (path, 7, 4)] {
        let page = f.read(json!({"path":path,"start_line":start_line})).await;
        assert_eq!(page["lines"], json!([]));
        assert_eq!(page["end_line"], 0);
        assert_eq!(page["total_lines"], count);
        assert_eq!(page["has_more"], false);
        assert_eq!(page["next_start_line"], Value::Null);
    }
    f.service.finish().await.unwrap();
}

#[tokio::test]
async fn file_checks_permission_and_converted_source() {
    let f = Fixture::new().await;
    let source = f.a.join("table.csv");
    let entry = f
        .service
        .store
        .files()
        .unwrap()
        .into_iter()
        .find(|file| file.source_path.as_deref() == source.to_str())
        .unwrap();
    let converted = f.read(json!({"path":source})).await;
    assert_eq!(converted["converted"], true);
    assert_eq!(converted["title"], "table.csv");
    assert_eq!(converted["path"], json!(source));
    assert!(converted["lines"]
        .as_array()
        .unwrap()
        .iter()
        .any(|line| line.as_str().unwrap().contains("convertedneedle")));
    assert_eq!(f.read(json!({"path":entry.path})).await, converted);
    let missing = f
        .request(&f.key, json!({"path":f.a.join("missing.md")}))
        .await;
    assert_eq!(missing.status(), 404);
    let outside = f.b.join("private.md");
    assert_eq!(
        f.request(&f.key, json!({"path":outside})).await.status(),
        403
    );
    assert_eq!(
        f.request(&f.global, json!({"path":outside})).await.status(),
        200
    );
    fs::write(f.a.join("not-indexed.md"), "not indexed").unwrap();
    for path in [f.a.join("not-indexed.md"), f.a.clone()] {
        assert_eq!(f.request(&f.key, json!({"path":path})).await.status(), 404);
    }
    fs::remove_file(&entry.path).unwrap();
    assert_eq!(
        f.request(&f.key, json!({"path":source})).await.status(),
        404
    );
    f.service.finish().await.unwrap();
}

#[tokio::test]
async fn file_rejects_bad_auth_parameters_and_non_text() {
    let f = Fixture::new().await;
    let path = f.a.join("one.md");
    assert_eq!(
        f.request("invalid", json!({"path":path})).await.status(),
        401
    );
    let get = reqwest::Client::new()
        .get(&f.url)
        .bearer_auth(&f.key)
        .send()
        .await
        .unwrap();
    assert_eq!(get.status(), 405);
    let sep = std::path::MAIN_SEPARATOR;
    let traversal = format!("{}{sep}sub{sep}..{sep}one.md", f.a.display());
    for body in [
        json!({"path":path,"unknown":true}),
        json!({"path":path,"max_lines":401}),
        json!({"path":path,"max_lines":0}),
        json!({"path":path,"start_line":-1}),
        json!({"path":path,"start_line":0}),
        json!({"path":path,"start_line":1.5}),
        json!({"path":path,"max_lines":null}),
        json!({"path":"relative.md"}),
        json!({"path":traversal}),
        json!({"path":"invalid\0x"}),
        json!({"path":"x".repeat(4097)}),
        json!({}),
    ] {
        assert_eq!(
            f.request(&f.key, body.clone()).await.status(),
            400,
            "{body}"
        );
    }
    for content in [
        b"# coding: utf-8\n\xff".as_slice(),
        b"header\nbody\0".as_slice(),
        b"\x7fELF executable".as_slice(),
        b"\x89PNG\r\n\x1a\nimage".as_slice(),
        b"%PDF-1.7\nraw PDF".as_slice(),
        b"PK\x03\x04raw archive".as_slice(),
    ] {
        fs::write(&path, content).unwrap();
        assert_eq!(
            f.request(&f.key, json!({"path":path,"max_lines":1}))
                .await
                .status(),
            422
        );
    }
    f.service.finish().await.unwrap();
}

#[tokio::test]
async fn file_reads_indexed_legacy_encodings_and_text_controls() {
    let f = Fixture::new().await;
    let gbk = "这份文档介绍软件开发过程中常见的问题和解决办法。\n第二行：读取简体中文原文。";
    let big5 = "# coding: big5\n繁體中文文件的第二行";
    let utf16 = "UTF-16 正文\r\n第二行有一个表情 😀\r\n最后一行";
    let controls = "第一页\u{c}第二页\n第三页\u{b}\u{1b}\t保留行号";
    let mut utf16_le = vec![0xff, 0xfe];
    utf16_le.extend(utf16.encode_utf16().flat_map(u16::to_le_bytes));
    let mut utf16_be = vec![0xfe, 0xff];
    utf16_be.extend(utf16.encode_utf16().flat_map(u16::to_be_bytes));
    let samples = [
        ("gbk.txt", encoding_rs::GBK.encode(gbk).0.into_owned(), gbk),
        (
            "big5.txt",
            encoding_rs::BIG5.encode(big5).0.into_owned(),
            big5,
        ),
        ("utf16-le.txt", utf16_le, utf16),
        ("utf16-be.txt", utf16_be, utf16),
        ("controls.txt", controls.as_bytes().to_vec(), controls),
    ];
    for (name, bytes, _) in &samples {
        fs::write(f.a.join(name), bytes).unwrap();
    }
    f.service.store.scan(f.a.to_str().unwrap(), |_| {}).unwrap();
    for (name, bytes, expected) in samples {
        // Check the line coordinates against the index's own decoded text.
        let indexed = crate::document_text::decode(&bytes).unwrap().body;
        assert_eq!(indexed, expected, "{name}");
        let readable = indexed.replace(['\u{c}', '\u{b}', '\u{1b}'], "\u{fffd}");
        let lines = indexed_lines(&readable);
        let path = f.a.join(name);
        let page = f.read(json!({"path":path})).await;
        assert_eq!(page["lines"], json!(lines), "{name}");
        let page = f
            .read(json!({"path":path,"start_line":2,"max_lines":1}))
            .await;
        assert_eq!(page["lines"], json!([lines[1]]), "{name}");
        assert_eq!(page["total_lines"], lines.len(), "{name}");
    }
    f.service.finish().await.unwrap();
}

#[tokio::test]
async fn file_rejects_indexed_path_retargeted_outside_its_root() {
    let f = Fixture::new().await;
    let path = f.a.join("one.md");
    let outside = f.b.join("private.md");
    #[cfg(unix)]
    {
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&outside, &path).unwrap();
    }
    #[cfg(windows)]
    {
        // A directory junction can be created without Windows developer mode.
        let original = f.a.with_extension("moved");
        fs::rename(&f.a, &original).unwrap();
        fs::write(f.b.join("one.md"), "outside").unwrap();
        let output = std::process::Command::new("cmd")
            .args(["/d", "/c", "mklink", "/j"])
            .args([&f.a, &f.b])
            .output()
            .unwrap();
        assert!(output.status.success(), "mklink failed: {:?}", output);
    }
    assert_eq!(f.request(&f.key, json!({"path":path})).await.status(), 403);
    assert_eq!(
        f.request(&f.global, json!({"path":path})).await.status(),
        403
    );
    #[cfg(windows)]
    {
        // Remove the junction itself so fixture cleanup never walks the target.
        fs::remove_dir(&f.a).unwrap();
        assert!(outside.is_file());
    }
    f.service.finish().await.unwrap();
}

fn indexed_lines(text: &str) -> Vec<&str> {
    crate::text::Lines::new(text)
        .spans
        .into_iter()
        .map(|(start, end)| &text[start..end])
        .collect()
}

fn page(input: &str, start_line: usize, max_lines: usize) -> FilePage {
    page_bytes(input.as_bytes(), start_line, max_lines)
}

fn page_bytes(input: &[u8], start_line: usize, max_lines: usize) -> FilePage {
    let mut page = FilePage {
        path: String::new(),
        title: String::new(),
        converted: false,
        start_line,
        end_line: 0,
        total_lines: 0,
        has_more: false,
        truncated_by_bytes: false,
        next_start_line: None,
        lines: vec![],
    };
    read_lines(
        io::Cursor::new(input),
        &mut page,
        max_lines,
        &CancellationToken::new(),
        Instant::now() + DEADLINE,
    )
    .unwrap();
    page
}

#[test]
fn file_byte_budget_preserves_line_and_utf8_boundaries() {
    let oversized = "汉".repeat(MAX_PAGE_BYTES / 2);
    let document = format!("first\n{oversized}\nlast");
    let first = page(&document, 1, 400);
    assert_eq!(first.lines, ["first"]);
    assert_eq!(first.total_lines, 3);
    assert!(first.truncated_by_bytes && first.has_more);
    assert_eq!(first.next_start_line, Some(2));

    let second = page(&document, 2, 400);
    assert_eq!(second.lines.len(), 1);
    assert!(oversized.starts_with(&second.lines[0]));
    assert!(serde_json::to_vec(&second.lines).unwrap().len() <= MAX_PAGE_BYTES + 2);
    assert_eq!(second.next_start_line, Some(3));
    assert_eq!(page(&document, 3, 400).lines, ["last"]);
    let exact = format!("{}\n\nlast", "a".repeat(MAX_PAGE_BYTES - 3));
    assert_eq!(page(&exact, 1, 400).next_start_line, Some(2));
    assert_eq!(page(&exact, 2, 400).lines, ["", "last"]);

    let many = "line\n".repeat(401);
    assert_eq!(page(&many, 1, 400).end_line, 400);
    assert_eq!(page(&many, 401, 400).lines, ["line", ""]);
}

#[test]
fn file_matches_index_line_endings_including_final_spans() {
    for text in [
        "L1\rL2\rL3\nL4",
        "A\r\r\nB\r\nC",
        "x\n",
        "x\r",
        "x\r\n",
        "\r",
        "\n",
        "\r\n",
        "x\r\r\n",
    ] {
        let expected = indexed_lines(text);
        let all = page(text, 1, 400);
        assert_eq!(all.lines, expected, "{text:?}");
        assert_eq!(all.total_lines, expected.len(), "{text:?}");
        for (index, line) in expected.iter().enumerate() {
            let single = page(text, index + 1, 1);
            assert_eq!(single.lines, [*line], "{text:?}");
            assert_eq!(single.has_more, index + 1 < expected.len(), "{text:?}");
        }
    }
}

#[test]
fn file_matches_index_when_cr_ends_a_read_block() {
    let prefix = "a".repeat(CHUNK_BYTES - 1);
    for suffix in ["\r\nnext", "\rnext", "\r"] {
        let text = format!("{prefix}{suffix}");
        let expected = indexed_lines(&text);
        let all = page(&text, 1, 400);
        assert_eq!(all.lines, expected);
        assert_eq!(all.total_lines, expected.len());
        assert_eq!(page(&text, 2, 1).lines, [expected[1]]);
    }
}

#[test]
fn file_decodes_gbk_character_across_read_blocks() {
    let prefix = "a".repeat(CHUNK_BYTES - 1);
    let text = format!("{prefix}汉字\r\n第二行：这里是一份用于验证读取编码的中文样例。");
    let bytes = encoding_rs::GBK.encode(&text).0;
    assert!(bytes.len() > CHUNK_BYTES);
    assert_eq!(
        &bytes[CHUNK_BYTES - 1..CHUNK_BYTES + 1],
        encoding_rs::GBK.encode("汉").0.as_ref()
    );
    let decoded = crate::document_text::decode(&bytes).unwrap().body;
    assert_eq!(decoded, text);
    let page = page_bytes(&bytes, 1, 400);
    assert_eq!(page.lines, indexed_lines(&decoded));
}

#[test]
fn file_detects_gbk_after_an_ascii_declaration_window() {
    let prefix = "a".repeat(DECLARATION_BYTES);
    let text = format!("{prefix}\n这是一个中文原文读取测试，文件前面只使用英文字母。\r最后一行");
    let bytes = encoding_rs::GBK.encode(&text).0;
    assert!(bytes[..DECLARATION_BYTES].is_ascii());
    let decoded = crate::document_text::decode(&bytes).unwrap().body;
    assert_eq!(decoded, text);
    let page = page_bytes(&bytes, 2, 400);
    assert_eq!(page.lines, indexed_lines(&decoded)[1..]);
    assert_eq!(page.total_lines, 3);
}
