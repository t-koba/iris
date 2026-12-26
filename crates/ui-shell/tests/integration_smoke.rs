#[path = "integration/mod.rs"]
mod integration;

#[cfg(feature = "video")]
#[tokio::test]
async fn media_worker_returns_video_preview_without_starting_the_desktop() {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../thumb-preview/tests/fixtures/red-blue-32x16.mp4");
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_Iris"))
        .arg("--iris-media-worker")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(&("Video", path, 16)).unwrap())
        .await
        .unwrap();
    let result = tokio::time::timeout(std::time::Duration::from_secs(30), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(result.status.success());
    let frame = image::load_from_memory(result.stdout.strip_prefix(b"2\n").unwrap()).unwrap();
    assert_eq!((frame.width(), frame.height()), (16, 8));
}
