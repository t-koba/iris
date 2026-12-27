#[path = "integration/mod.rs"]
mod integration;

#[cfg(feature = "video")]
#[tokio::test]
async fn media_worker_returns_video_preview_without_starting_the_desktop() {
    use std::process::Stdio;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../thumb-preview/tests/fixtures/red-blue-32x16.mp4");
    for (ranged, edge) in [(false, Some(16)), (true, Some(16)), (false, None)] {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_Iris"))
                .arg("--iris-media-worker")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let mut input = child.stdin.take().unwrap();
            let bytes = std::fs::read(&path).unwrap();
            let name = if ranged {
                std::path::Path::new("remote.mp4")
            } else {
                &path
            };
            let mut request =
                serde_json::to_vec(&("Video", name, edge, ranged.then_some(bytes.len()))).unwrap();
            request.push(b'\n');
            input.write_all(&request).await.unwrap();
            if ranged {
                let output = child.stdout.as_mut().unwrap();
                assert_eq!(output.read_u8().await.unwrap(), b'R');
                assert_eq!(output.read_u64().await.unwrap(), 0);
                input.write_all(&bytes).await.unwrap();
            }
            drop(input);
            let result = child.wait_with_output().await.unwrap();
            assert!(result.status.success());
            if edge.is_none() {
                assert_eq!(result.stdout, b"2\n");
                return;
            }
            let frame =
                image::load_from_memory(result.stdout.strip_prefix(b"2\n").unwrap()).unwrap();
            assert_eq!((frame.width(), frame.height()), (16, 8));
        })
        .await
        .unwrap();
    }
}
