use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};

fn png() -> String {
    let pixels = image::DynamicImage::new_rgb8(12, 8);
    let mut data = std::io::Cursor::new(Vec::new());
    pixels.write_to(&mut data, image::ImageFormat::Png).unwrap();
    STANDARD.encode(data.into_inner())
}

#[tokio::test]
async fn image_uploads_reach_json_and_stream_models_without_creating_attachment_files() {
    let f = Fixture::new().await;
    let key = f.key("images").await;
    let key = key["key"].as_str().unwrap();
    let answer = prepare_answer(&f, false).await;
    let dir = f.service.data_dir.join("chat-images");
    assert!(!dir.exists());
    let model = tokio::spawn(async move {
        for question in ["看一下图片", "请结合知识库分析图片内容"] {
            let (stream, payload) = next_request(&answer).await;
            let user = payload["messages"]
                .as_array()
                .unwrap()
                .iter()
                .rev()
                .find(|message| message["role"] == "user")
                .unwrap();
            let parts = user["content"].as_array().unwrap();
            assert!(parts
                .iter()
                .any(|part| part["text"].as_str().is_some_and(|s| s.contains(question))));
            assert!(parts.iter().any(|part| part["type"] == "image_url"
                && part["image_url"]["url"]
                    .as_str()
                    .is_some_and(|s| s.starts_with("data:image/png;base64,"))));
            send_delta(stream, json!({"content":"本地图像验证成功"})).await;
        }
    });
    let image = png();
    let response = ask(
        &f.url,
        key,
        json!({"question":"看一下图片","images":[{"data":image}]}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.json::<Value>().await.unwrap()["answer"],
        "本地图像验证成功"
    );
    assert!(!dir.exists());
    let response = ask(&f.url, key, json!({"images":[{"data":format!("data:image/png;base64,{image}"),"mime":"image/png","name":"sample.png"}],"stream":true})).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.headers()["content-type"]
        .to_str()
        .unwrap()
        .starts_with("text/event-stream"));
    let body = response.text().await.unwrap();
    assert!(body.contains("event: done") && body.contains("本地图像验证成功"));
    assert!(!dir.exists());
    model.await.unwrap();
    f.finish().await;
}

#[tokio::test]
async fn image_request_limits_reject_bad_inputs_before_contacting_the_model() {
    let f = Fixture::new().await;
    let key = f.key("images").await;
    let key = key["key"].as_str().unwrap();
    let answer = prepare_answer(&f, false).await;
    let photo = json!({"data":png()});
    let oversized = STANDARD.encode(vec![0; 5 * 1024 * 1024 + 1]);
    for (input, status, code) in [
        (
            json!({"images":vec![photo.clone(); 5]}),
            400,
            "invalid_request",
        ),
        (
            json!({"images":[{"data":oversized}]}),
            413,
            "chat_image_too_large",
        ),
        (
            json!({"images":[{"data":STANDARD.encode(b"<svg/>") ,"mime":"image/png"}]}),
            400,
            "bad_chat_image",
        ),
        (
            json!({"images":[{"data":STANDARD.encode(b"\x89PNG\r\n\x1a\n") }]}),
            400,
            "bad_chat_image",
        ),
        (
            json!({"images":[{"data":format!("data:image/gif;base64,{}", png())}]}),
            400,
            "bad_chat_image",
        ),
        (
            json!({"images":[{"data":png(),"mime":"image/jpeg"}]}),
            400,
            "bad_chat_image",
        ),
        (
            json!({"images":[{"data":png(),"path":"ignore"}]}),
            400,
            "invalid_request",
        ),
        (
            json!({"images":[{"data":png(),"mime":null}]}),
            400,
            "invalid_request",
        ),
        (json!({"question":" ","images":[]}), 400, "invalid_request"),
        (
            json!({"question":"界".repeat(90_000)}),
            413,
            "request_too_large",
        ),
        (
            json!({"question":"界".repeat(90_000),"images":[photo]}),
            413,
            "request_too_large",
        ),
        (
            json!({"images":[{"data":"A".repeat(28 * 1024 * 1024)}]}),
            413,
            "request_too_large",
        ),
    ] {
        let response = ask(&f.url, key, input).await;
        assert_eq!(response.status().as_u16(), status);
        assert_eq!(
            response.json::<Value>().await.unwrap()["error"]["code"],
            code
        );
    }
    assert!(!f.service.data_dir.join("chat-images").exists());
    assert!(
        tokio::time::timeout(Duration::from_millis(50), answer.accept())
            .await
            .is_err()
    );
    f.finish().await;
}

#[tokio::test]
async fn image_model_failure_has_fixed_json_and_stream_errors() {
    let f = Fixture::new().await;
    let key = f.key("images").await;
    let key = key["key"].as_str().unwrap();
    let answer = prepare_answer(&f, false).await;
    let deepseek = "Failed to deserialize the JSON body into the target type: messages[0].content: unknown variant `image_url`, expected `text`";
    let cases = [
        (false, "fixture-private-vision-model does not support image input"),
        (true, "Invalid content type. image_url is only supported by certain models. fixture-private-vision-model"),
        (false, deepseek),
        (true, deepseek),
    ];
    let model = tokio::spawn(async move {
        for (_, diagnostic) in cases {
            let (mut socket, _) = next_request(&answer).await;
            let body = json!({"error":{"message":diagnostic}}).to_string();
            socket.write_all(format!("HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
        }
    });
    for (stream, _) in cases {
        let response = ask(
            &f.url,
            key,
            json!({"images":[{"data":png()}],"stream":stream}),
        )
        .await;
        assert_eq!(response.status().as_u16(), if stream { 200 } else { 400 });
        let body = response.text().await.unwrap();
        assert!(body.contains("image_input_unsupported"));
        assert!(!body.contains("fixture-private-vision-model"));
        assert!(!body.contains("Failed to deserialize the JSON body"));
        if stream {
            assert!(body.contains(r#""status":400"#));
        }
    }
    model.await.unwrap();
    f.finish().await;
}
