use super::*;
use serde_json::json;

const PNG: &[u8] = b"\x89PNG\r\n\x1a\nfixture";

#[tokio::test]
async fn http_figure_checks_index_scope_and_asset_type() {
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("first");
    let second = dir.path().join("second");
    for root in [&first, &second] {
        fs::create_dir(root).unwrap();
        fs::write(root.join("chart.png"), PNG).unwrap();
        fs::write(root.join("chart.svg"), "<svg/>").unwrap();
        fs::write(
            root.join("article.md"),
            "# Report\n\n![Chart](chart.png)\n![Vector](chart.svg)\n",
        )
        .unwrap();
    }
    let first = first.canonicalize().unwrap();
    let second = second.canonicalize().unwrap();
    let source = first.join("article.md");
    let listed = figures::source_figures(&source, &[(1, 4)], false);
    let id = &listed
        .iter()
        .find(|figure| figure.caption == "Chart")
        .unwrap()
        .id;
    let svg = &listed
        .iter()
        .find(|figure| figure.caption == "Vector")
        .unwrap()
        .id;

    let service = Service::open(dir.path().join("data")).unwrap();
    for root in [&first, &second] {
        let indexed = service.store.add_root(root).unwrap();
        service.store.scan(&indexed, |_| {}).unwrap();
    }
    let listen = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listen.local_addr().unwrap().port();
    drop(listen);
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
    let action = serde_json::from_value(json!({
        "action":"create_scoped_key", "name":"figures", "paths":[first],
    }))
    .unwrap();
    let key = service.api.manage(action, &service).await.unwrap();
    let key = key["key"].as_str().unwrap();
    let client = reqwest::Client::new();
    let url = format!("http://127.0.0.1:{port}/v1/figure");
    let get = |path: &Path, id: &str| {
        client
            .get(&url)
            .bearer_auth(key)
            .query(&[("path", path.to_str().unwrap()), ("id", id)])
            .send()
    };
    let response = get(&source, id).await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["content-type"], "image/png");
    assert_eq!(response.headers()["x-content-type-options"], "nosniff");
    assert_eq!(response.headers()["cache-control"], "private, max-age=300");
    assert_eq!(response.bytes().await.unwrap().as_ref(), PNG);
    let separator = std::path::MAIN_SEPARATOR;
    let traversal = PathBuf::from(format!(
        "{}{separator}..{separator}second{separator}article.md",
        first.display()
    ));
    for (path, id, status) in [
        (second.join("article.md"), id.as_str(), 403),
        (first.join("not-indexed.md"), id.as_str(), 404),
        (traversal, id.as_str(), 400),
        (source.clone(), "ABCDEF1234567890", 400),
        (source.clone(), svg.as_str(), 404),
    ] {
        let response = get(&path, id).await.unwrap();
        assert_eq!(response.status(), status);
        let body = response.text().await.unwrap();
        assert!(!body.contains("article.md") && !body.contains("not-indexed.md"));
    }
    service.finish().await.unwrap();
}

#[test]
fn query_requires_exactly_one_path_and_id() {
    for query_string in [
        "",
        "?path=x",
        "?id=0123456789abcdef",
        "?path=&id=0123456789abcdef",
        "?path=%00x&id=0123456789abcdef",
        "?path=x&id=0123456789abcdef&id=0123456789abcdef",
        "?path=x&id=0123456789abcdef&extra=1",
        "?path=x&path=y",
        "?path=x&id=0123456789abcdef&",
    ] {
        let uri = format!("/v1/figure{query_string}").parse().unwrap();
        assert_eq!(
            query(&uri).unwrap_err().status,
            StatusCode::BAD_REQUEST,
            "{uri}"
        );
    }
}

#[cfg(any(unix, windows))]
#[test]
fn asset_rejects_symlink_escape_and_invalid_sizes() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let root = base.join("source");
    fs::create_dir(&root).unwrap();
    let source = root.join("article.md");
    let outside = base.join("outside.png");
    fs::write(&outside, PNG).unwrap();
    let link = root.join("link.png");
    let document = IndexedDocument {
        source: source.clone(),
        output: source,
        converted: false,
        display: String::new(),
    };
    assert!(asset(&document, &outside).is_none());
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(&outside, &link);
    #[cfg(windows)]
    let linked = std::os::windows::fs::symlink_file(&outside, &link);
    match linked {
        Ok(()) => assert!(asset(&document, &link).is_none()),
        #[cfg(windows)]
        Err(error) if error.raw_os_error() == Some(1314) => {
            // A junction exercises ancestor escape without symlink privileges.
            let junction = root.join("junction");
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&junction)
                .arg(&base)
                .output()
                .unwrap()
                .status;
            assert!(status.success());
            assert!(asset(&document, &junction.join("outside.png")).is_none());
            fs::remove_dir(junction).unwrap();
        }
        Err(error) => panic!("cannot create fixture link: {error}"),
    }
    let empty = root.join("empty.png");
    let file = fs::File::create(&empty).unwrap();
    assert!(asset(&document, &empty).is_none());
    file.set_len(figures::MAX_ASSET_BYTES + 1).unwrap();
    assert!(asset(&document, &empty).is_none());
}
