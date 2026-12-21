use super::*;
use serde_json::json;

const PNG: &[u8] = b"\x89PNG\r\n\x1a\nfixture";

pub(crate) struct ExcludedImages {
    pub path: PathBuf,
    chart: Vec<u8>,
    excluded: Vec<(String, Vec<u8>)>,
}

impl ExcludedImages {
    pub(crate) fn new(store: &Store, root: &Path, folder: &Path) -> Self {
        let path = folder.join("report.md");
        let excluded_dir = folder.join("excluded");
        fs::create_dir(&excluded_dir).unwrap();
        let mut body = "Sales rose this quarter. ".to_owned();
        let mut excluded = Vec::new();
        for index in 0..=figures::MAX_PER_CANDIDATE {
            let name = format!("private-{index}.png");
            let bytes = format!("private-image-fixture-{index}").into_bytes();
            fs::write(excluded_dir.join(&name), &bytes).unwrap();
            body.push_str(&format!("![Private](excluded/{name}) "));
            excluded.push((figures::asset_id(&bytes), bytes));
        }
        let charts = folder.join("charts");
        fs::create_dir(&charts).unwrap();
        let chart = figures::test_png(300, 200, 7);
        fs::write(charts.join("chart.png"), &chart).unwrap();
        let link = if cfg!(windows) {
            "Charts/Chart.PNG"
        } else {
            "charts/chart.png"
        };
        body.push_str(&format!("![Sales chart]({link})\n"));
        fs::write(&path, body).unwrap();
        store.scan(root.to_str().unwrap(), |_| {}).unwrap();
        store.remove_path(&excluded_dir).unwrap();
        Self {
            path,
            chart,
            excluded,
        }
    }

    pub(crate) async fn assert_downloads(&self, url: &str, key: &str, id: &str) {
        let client = reqwest::Client::new();
        let get = |id: &str| {
            client
                .get(format!("{url}/v1/figure"))
                .bearer_auth(key)
                .query(&[("path", self.path.to_str().unwrap()), ("id", id)])
                .send()
        };
        let chart = get(id).await.unwrap();
        assert_eq!(chart.status(), 200);
        assert_eq!(chart.bytes().await.unwrap().as_ref(), self.chart);
        for (id, secret) in &self.excluded {
            let response = get(id).await.unwrap();
            assert_eq!(response.status(), 404);
            let body = response.text().await.unwrap();
            assert!(body.contains("figure_not_found"));
            assert!(!body.contains("report.md"));
            assert!(!body.contains("excluded"));
            assert!(!body.contains(std::str::from_utf8(secret).unwrap()));
            assert!(!body.contains(self.path.parent().unwrap().to_str().unwrap()));
        }
    }
}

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
    let converted_source = first.join("table.csv");
    fs::write(&converted_source, "name,value\nchart,1\n").unwrap();
    service.store.scan(first.to_str().unwrap(), |_| {}).unwrap();
    let converted_output = service
        .store
        .files()
        .unwrap()
        .into_iter()
        .find_map(|file| {
            (file.source_path.as_deref() == converted_source.to_str())
                .then(|| PathBuf::from(file.path))
        })
        .unwrap();
    let output_dir = converted_output.parent().unwrap();
    let stray = figures::test_png(300, 200, 8);
    let mineru = figures::test_png(300, 200, 9);
    let unregistered = figures::test_png(300, 200, 10);
    fs::write(output_dir.join("stray.png"), &stray).unwrap();
    let other = output_dir.join("other").join(".sag-mineru-assets");
    fs::create_dir_all(&other).unwrap();
    fs::write(other.join("stray.png"), &unregistered).unwrap();
    let mineru_dir = output_dir.join(".sag-mineru-assets");
    fs::create_dir_all(&mineru_dir).unwrap();
    fs::write(mineru_dir.join("chart.png"), &mineru).unwrap();
    let collector = figures::FigureCollector::new(&converted_output).unwrap();
    let distant = figures::test_png(300, 200, 11);
    let distant_id = collector.add_bytes(&distant, "png", "Fig. 3.2: Sales", Some(7)).unwrap().unwrap();
    let text = format!(
        concat!(
            "See Figure 3.2. ![Stray](stray.png)\n",
            "![Unregistered](other/.sag-mineru-assets/stray.png)\n",
            "![FiLe:private](.sag-mineru-assets/chart.png)\n",
            "{}<!--sag-figure:{}-->\n",
        ),
        "\n".repeat(30), distant_id,
    );
    fs::write(&converted_output, collector.finalize(&text).unwrap()).unwrap();
    figures::publish(&converted_output).unwrap();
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
    let stray_id = figures::asset_id(&stray);
    let unregistered_id = figures::asset_id(&unregistered);
    for (path, id, status) in [
        (second.join("article.md"), id.as_str(), 403),
        (first.join("not-indexed.md"), id.as_str(), 404),
        (traversal, id.as_str(), 400),
        (source.clone(), "ABCDEF1234567890", 400),
        (source.clone(), "0123456789abcdef", 404),
        (source.clone(), svg.as_str(), 404),
        (converted_source.clone(), stray_id.as_str(), 404),
        (converted_source.clone(), unregistered_id.as_str(), 404),
    ] {
        let response = get(&path, id).await.unwrap();
        assert_eq!(response.status(), status);
        let body = response.text().await.unwrap();
        assert!(!body.contains("article.md") && !body.contains("not-indexed.md"));
    }
    let mineru_id = figures::asset_id(&mineru);
    let response = get(&converted_source, &mineru_id).await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.bytes().await.unwrap().as_ref(), mineru);
    let response = get(&converted_source, &distant_id).await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.bytes().await.unwrap().as_ref(), distant);
    let candidate = Candidate {
        id: 0,
        document_id: 0,
        path: converted_output.to_str().unwrap().into(),
        source_path: None,
        title: String::new(),
        heading: String::new(),
        content: String::new(),
        start_line: 1,
        end_line: 3,
        source_ranges: vec![],
        source_spans: vec![],
        figures: vec![],
        table_row: false,
        bm25: 0.0,
        score: 0.0,
        previous_score: None,
        order: 0,
        hash: String::new(),
    };
    let cited = for_citation(
        &service.store,
        &KeyScope::All,
        &candidate,
        &CancellationToken::new(),
    );
    assert_eq!(cited.figures.len(), 2);
    assert_eq!(cited.figures[0].id, mineru_id);
    assert!(cited.figures[0].caption.is_empty());
    assert_eq!(cited.figures[1].id, distant_id);
    assert_eq!(cited.figures[1].page, Some(7));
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
    let service = Service::open(base.join("data")).unwrap();
    service.store.add_root(&root).unwrap();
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
    let checked = |path: &Path| asset(&service.store, &KeyScope::All, &document, path);
    assert!(checked(&outside).is_none());
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(&outside, &link);
    #[cfg(windows)]
    let linked = std::os::windows::fs::symlink_file(&outside, &link);
    match linked {
        Ok(()) => assert!(checked(&link).is_none()),
        #[cfg(windows)]
        Err(error) if error.raw_os_error() == Some(1314) => {}
        Err(error) => panic!("cannot create fixture link: {error}"),
    }
    let inside = root.join("inside");
    fs::create_dir(&inside).unwrap();
    fs::write(inside.join("chart.png"), PNG).unwrap();
    assert!(checked(&inside.join("chart.png")).is_some());
    for target in [&inside, &base] {
        let alias = root.join("alias");
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, &alias).unwrap();
        #[cfg(windows)]
        {
            let result = std::process::Command::new("cmd")
                .args(["/D", "/C", "mklink", "/J"])
                .arg(&alias)
                .arg(target)
                .output()
                .unwrap();
            assert!(result.status.success(), "{result:?}");
        }
        let file = if target == &inside {
            "chart.png"
        } else {
            "outside.png"
        };
        assert!(checked(&alias.join(file)).is_none());
        #[cfg(unix)]
        fs::remove_file(&alias).unwrap();
        #[cfg(windows)]
        fs::remove_dir(&alias).unwrap();
    }
    let empty = root.join("empty.png");
    let file = fs::File::create(&empty).unwrap();
    assert!(checked(&empty).is_none());
    file.set_len(figures::MAX_ASSET_BYTES + 1).unwrap();
    assert!(checked(&empty).is_none());
}
