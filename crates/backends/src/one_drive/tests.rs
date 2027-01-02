use super::*;
use iris_core_domain::{
    backend_adapter::BackendAdapter,
    types::{
        error::BackendError,
        list::{ListCursor, ListedEntry},
        metadata::MetadataLevel,
        object::{BackendId, ObjectKey, ObjectRef, StableId},
        options::ConflictResolution,
        progress::ByteRange,
    },
};
use std::{
    net::SocketAddr,
    sync::{
        atomic::{AtomicUsize, Ordering::Relaxed},
        Arc,
    },
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    task::JoinHandle,
    time::timeout,
};

const TOKEN: &str = "mock-graph-token";
const ROOT: &str = r#"{"id":"disk!root","name":"root","folder":{}}"#;
const FILE: &str = r#"{"id":"disk!file","name":"雪 #1.raw","file":{"mimeType":"image/example"}}"#;
const DEADLINE: Duration = Duration::from_secs(5);

#[async_trait]
impl AccessTokenProvider for Tokens {
    async fn access_token(&self) -> Result<String, GraphError> {
        self.0.fetch_add(1, Relaxed);
        Ok(TOKEN.into())
    }
}

#[derive(Clone, Default)]
struct Tokens(Arc<AtomicUsize>);

impl Tokens {
    fn calls(&self) -> usize {
        self.0.load(Relaxed)
    }
}

struct Mock(TcpListener);

impl Mock {
    async fn bind() -> Self {
        Self(TcpListener::bind("127.0.0.1:0").await.unwrap())
    }

    fn addr(&self) -> SocketAddr {
        self.0.local_addr().unwrap()
    }

    fn origin(&self) -> String {
        format!("http://{}", self.addr())
    }

    fn adapter(&self, tokens: &Tokens, max_json_bytes: usize) -> OneDriveAdapter {
        OneDriveAdapter::new(
            self.client(tokens, max_json_bytes),
            BackendId("test-drive".into()),
        )
    }

    fn client(&self, tokens: &Tokens, max_json_bytes: usize) -> GraphClient {
        GraphClient::build(
            tokens.clone(),
            GraphLimits {
                connect_timeout: DEADLINE,
                read_idle_timeout: DEADLINE,
                max_json_bytes,
                max_thumbnail_bytes: 1024,
                upload_chunk_bytes: FRAGMENT_ALIGNMENT,
            },
            Url::parse(&format!("{}/v1.0/", self.origin())).unwrap(),
        )
        .unwrap()
    }

    fn serve(self, replies: Vec<String>) -> JoinHandle<Vec<String>> {
        tokio::spawn(async move {
            timeout(DEADLINE, async move {
                let mut requests = Vec::new();
                for reply in replies {
                    let (mut socket, _) = self.0.accept().await.unwrap();
                    let mut request = Vec::new();
                    while !request.ends_with(b"\r\n\r\n") {
                        assert!(request.len() < 8192, "oversized mock request");
                        request.push(socket.read_u8().await.unwrap());
                    }
                    let len =
                        header_value(std::str::from_utf8(&request).unwrap(), "content-length")
                            .map_or(0, |n| n.parse().unwrap());
                    assert!(len <= FRAGMENT_ALIGNMENT, "oversized mock request body");
                    let offset = request.len();
                    request.resize(offset + len, 0);
                    socket.read_exact(&mut request[offset..]).await.unwrap();
                    requests.push(String::from_utf8(request).unwrap());
                    socket.write_all(reply.as_bytes()).await.unwrap();
                }
                requests
            })
            .await
            .expect("mock HTTP deadline")
        })
    }
}

fn reply(status: &str, headers: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nConnection: close\r\n{headers}Content-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

fn json(body: &str) -> String {
    reply("200 OK", "Content-Type: application/json\r\n", body)
}

fn chunked(status: &str, headers: &str, body: &str) -> String {
    format!("HTTP/1.1 {status}\r\nConnection: close\r\n{headers}Transfer-Encoding: chunked\r\n\r\n{:x}\r\n{body}\r\n0\r\n\r\n", body.len())
}

fn redirect(url: &str) -> String {
    reply("302 Found", &format!("Location: {url}\r\n"), "")
}

fn object(id: &str) -> ObjectRef {
    ObjectRef {
        key: ObjectKey {
            backend_id: BackendId("test-drive".into()),
            stable_id: StableId(id.into()),
        },
        display_path: "display only".into(),
        parent_stable_id: None,
        context: None,
        local_path_is_lossy: false,
    }
}

#[tokio::test]
async fn stable_identity_rechecks_the_live_parent_and_name() {
    let mut file = object("disk!file");
    file.display_path = "file.txt".into();
    file.parent_stable_id = Some(StableId("disk!parent".into()));

    let mock = Mock::bind().await;
    let tokens = Tokens::default();
    let adapter = mock.adapter(&tokens, 4096);
    let server = mock.serve(vec![json(
        r#"{"id":"disk!file","name":"file.txt","parentReference":{"id":"disk!parent"},"file":{}}"#,
    )]);
    assert_eq!(
        adapter.get_stable_id(&file).await.unwrap(),
        StableId("disk!file".into())
    );
    let requests = server.await.unwrap();
    assert!(requests[0].starts_with("GET /v1.0/me/drive/items/disk!file?"));

    let mock = Mock::bind().await;
    let adapter = mock.adapter(&tokens, 4096);
    let server = mock.serve(vec![json(
        r#"{"id":"disk!file","name":"file.txt","parentReference":{"id":"disk!other-parent"},"file":{}}"#,
    )]);
    assert!(matches!(
        adapter.get_stable_id(&file).await,
        Err(BackendError::Conflict { .. })
    ));
    let _ = server.await.unwrap();
}

fn target(request: &str) -> &str {
    let mut line = request.lines().next().unwrap().split(' ');
    assert_eq!(line.next(), Some("GET"));
    line.next().unwrap()
}

fn header_value<'a>(request: &'a str, name: &str) -> Option<&'a str> {
    request
        .lines()
        .skip(1)
        .take_while(|line| !line.is_empty())
        .filter_map(|line| line.split_once(':'))
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.trim())
}

fn graph_error<T>(result: Result<T, BackendError>, expected: GraphError) {
    match result {
        Err(BackendError::Internal(error)) => {
            assert_eq!(error.downcast_ref::<GraphError>(), Some(&expected))
        }
        Err(error) => panic!("unexpected backend error: {error}"),
        Ok(_) => panic!("expected {expected:?}"),
    }
}

struct RevokedTokens;

#[async_trait]
impl AccessTokenProvider for RevokedTokens {
    async fn access_token(&self) -> Result<String, GraphError> {
        Ok(TOKEN.into())
    }

    fn ensure_request_admission(&self) -> Result<(), GraphError> {
        Err(GraphError::TokenUnavailable)
    }
}

#[tokio::test]
async fn revoked_token_provider_denies_dispatch_after_token_retrieval() {
    let client = GraphClient::build(
        RevokedTokens,
        GraphLimits::default(),
        Url::parse("http://127.0.0.1:1/v1.0/").unwrap(),
    )
    .unwrap();
    // Without the admission gate, this local port would fail with a transport error.
    assert_eq!(
        client.root().await.err(),
        Some(GraphError::TokenUnavailable)
    );
}

struct RevokedAfterGraphRequest(Arc<AtomicUsize>);

#[async_trait]
impl AccessTokenProvider for RevokedAfterGraphRequest {
    async fn access_token(&self) -> Result<String, GraphError> {
        Ok(TOKEN.into())
    }

    fn ensure_request_admission(&self) -> Result<(), GraphError> {
        if self.0.fetch_add(1, Relaxed) == 0 {
            Ok(())
        } else {
            Err(GraphError::TokenUnavailable)
        }
    }
}

#[tokio::test]
async fn revocation_after_graph_redirect_prevents_preauthenticated_download() {
    let graph = Mock::bind().await;
    let client = GraphClient::build(
        RevokedAfterGraphRequest(Arc::default()),
        GraphLimits::default(),
        Url::parse(&format!("{}/v1.0/", graph.origin())).unwrap(),
    )
    .unwrap();
    let server = graph.serve(vec![redirect("http://127.0.0.1:1/file")]);
    assert_eq!(
        client.download("disk!file", None).await.err(),
        Some(GraphError::TokenUnavailable)
    );
    let requests = server.await.unwrap();
    assert_eq!(
        target(&requests[0]),
        "/v1.0/me/drive/items/disk!file/content"
    );
}

#[test]
fn drive_item_ids_are_opaque_but_remain_single_safe_path_segments() {
    let client = GraphClient::build(
        Tokens::default(),
        GraphLimits::default(),
        Url::parse(GRAPH_URL).unwrap(),
    )
    .unwrap();
    fn route(id: &str) -> [&str; 5] {
        ["me", "drive", "items", id, "children"]
    }
    for id in ["opaque=+%2f", "opaque?#", "unicode-雪"] {
        let url = client.item_url(id, None).unwrap();
        assert_eq!(
            url.path()
                .split('/')
                .filter(|part| !part.is_empty())
                .count(),
            5
        );
        assert!(url.path().starts_with("/v1.0/me/drive/items/"));
        let children = client.item_url(id, Some("children")).unwrap();
        let continuation = format!("{children}?skiptoken=next");
        assert!(client.next_link(&continuation, &route(id)).is_ok());
    }
    for id in ["", ".", "..", "path/child", "path\\child", "line\nbreak"] {
        assert_eq!(validate_id(id), Err(GraphError::InvalidItem));
    }
    let continuation = "https://graph.microsoft.com/v1.0/me/drive/items/opaque%3D%2B/children";
    assert!(client.next_link(continuation, &route("opaque=+")).is_ok());
    assert!(matches!(
        client.next_link(continuation, &route("other-folder")),
        Err(GraphError::InvalidNextLink)
    ));
    assert!(decode_path_segment("%2e%2e").is_none());
    assert!(decode_path_segment("%2f").is_none());
}

#[tokio::test]
async fn discovers_root_and_pages_with_unmodified_next_link() {
    let mock = Mock::bind().await;
    let origin = mock.origin();
    let tokens = Tokens::default();
    let adapter = mock.adapter(&tokens, 4096);
    // The opaque query contains repeated keys, literal '+' and different percent escape cases.
    let path = "/v1.0/me/drive/items/disk%21root/children?$skiptoken=a%2fb+Y%3D&x=1&x=%2F";
    let next = format!("{}{path}", mock.origin());
    let server = mock.serve(vec![
        json(ROOT), json(ROOT),
        json(&format!(r#"{{"value":[{{"id":"disk!dir","name":"Photos","folder":{{"childCount":1}}}},{{"id":"disk!special","name":"OneNote","package":{{}}}}],"@odata.nextLink":"{next}"}}"#)),
        json(r#"{"value":[{"id":"disk!file","name":"雪 #1.raw","file":{"mimeType":"image/example"},"size":1234,"lastModifiedDateTime":"2024-01-02T03:04:05Z","createdDateTime":"2024-01-01T00:00:00Z"}]}"#),
        json(r#"{"id":"disk!file","name":"雪 #1.raw","parentReference":{"id":"disk!root"}}"#),
    ]);
    assert_eq!(adapter.connect().await.unwrap().display_name, "OneDrive");
    let root = adapter.root().await.unwrap();
    assert_eq!(root.key.stable_id.0, "disk!root");
    assert!(root.parent_stable_id.is_none());
    let first = adapter.list_names(&root, None).await.unwrap();
    assert!(first.entries[0].name().is_dir);
    assert_eq!(first.entries[0].name().object_ref.display_path, "Photos");
    let untyped = first.entries[1].name();
    assert!(!untyped.is_dir);
    assert!(!untyped.is_type_known);
    assert!(untyped.is_inaccessible);
    assert_eq!(untyped.name, "OneNote");
    assert_eq!(first.next_cursor.as_ref().unwrap().0, next);
    let last = adapter.list_names(&root, first.next_cursor).await.unwrap();
    assert!(last.next_cursor.is_none());
    assert_eq!(first.entries[0].metadata_level(), MetadataLevel::L0);
    let ListedEntry::WithMeta(listed) = &last.entries[0] else {
        panic!("children page metadata missing");
    };
    assert_eq!(listed.size, Some(1234));
    assert_eq!(
        listed.mtime,
        Some(UNIX_EPOCH + Duration::from_secs(1_704_164_645))
    );
    assert_eq!(
        listed.ctime,
        Some(UNIX_EPOCH + Duration::from_secs(1_704_067_200))
    );
    let file = last.entries[0].name();
    assert_eq!(file.name, "雪 #1.raw");
    assert!(!file.is_dir);
    assert_eq!(file.object_ref.parent_stable_id, Some(root.key.stable_id));
    assert_eq!(
        adapter.get_stable_id(&file.object_ref).await.unwrap().0,
        "disk!file"
    );
    let requests = server.await.unwrap();
    assert!(target(&requests[0]).starts_with("/v1.0/me/drive/root?"));
    let first_page = Url::parse(&format!("{}{}", origin, target(&requests[2]))).unwrap();
    assert!(first_page
        .query_pairs()
        .any(|(key, value)| key == "$top" && value == "1000"));
    assert_eq!(target(&requests[3]), path);
    assert!(target(&requests[4]).starts_with("/v1.0/me/drive/items/disk!file?"));
    assert!(requests
        .iter()
        .all(|request| header_value(request, "authorization") == Some("Bearer mock-graph-token")));
    assert_eq!(tokens.calls(), 5);
}

#[tokio::test]
async fn selected_library_routes_root_listing_metadata_and_read() {
    let mock = Mock::bind().await;
    let download = Mock::bind().await;
    let tokens = Tokens::default();
    let client = mock.client(&tokens, 4096);
    let library = DocumentLibrary {
        id: "b!team+=%2f?#".into(),
        name: "Team Documents".into(),
    };
    let adapter =
        OneDriveAdapter::for_library(&client, BackendId("library".into()), &library).unwrap();
    let path =
        "/v1.0/drives/b%21team%2B%3D%252f%3F%23/items/disk%21root/children?$skiptoken=a%2fb+Y%3D";
    let next = format!("{}{path}", mock.origin());
    let location = format!("{}/blob?signature=mock", download.origin());
    let server = mock.serve(vec![
        json(ROOT),
        json(ROOT),
        json(&format!(r#"{{"value":[],"@odata.nextLink":"{next}"}}"#)),
        json(&format!(r#"{{"value":[{FILE}]}}"#)),
        json(FILE),
        redirect(&location),
        json(ROOT),
    ]);
    let download = download.serve(vec![reply("200 OK", "", "data")]);

    assert_eq!(adapter.connect().await.unwrap().display_name, library.name);
    let root = adapter.root().await.unwrap();
    assert_eq!(root.key.backend_id.0, "library");
    assert_eq!(root.key.stable_id.0, "disk!root");
    let first = adapter.list_names(&root, None).await.unwrap();
    assert_eq!(first.next_cursor.as_ref().unwrap().0, next);
    let last = adapter.list_names(&root, first.next_cursor).await.unwrap();
    assert!(last.next_cursor.is_none());
    let file = &last.entries[0].name().object_ref;
    assert_eq!(file.key.stable_id.0, "disk!file");
    assert_eq!(
        adapter.stat(file).await.unwrap().content_type.as_deref(),
        Some("image/example")
    );
    let mut read = adapter.read(file, None).await.unwrap();
    let mut body = String::new();
    read.stream.read_to_string(&mut body).await.unwrap();
    assert_eq!(body, "data");
    // Selecting a library leaves the original client on the default drive.
    client.root().await.unwrap();

    let requests = server.await.unwrap();
    let paths: Vec<_> = requests.iter().map(|request| target(request)).collect();
    let prefix = "/v1.0/drives/b!team+=%252f%3F%23";
    for root in &paths[..2] {
        assert!(root.starts_with(&format!("{prefix}/root?")));
    }
    assert!(paths[2].starts_with(&format!("{prefix}/items/disk!root/children?")));
    assert_eq!(paths[3], path);
    assert!(paths[4].starts_with(&format!("{prefix}/items/disk!file?")));
    assert_eq!(paths[5], format!("{prefix}/items/disk!file/content"));
    assert!(paths[6].starts_with("/v1.0/me/drive/root?"));
    let download = download.await.unwrap();
    assert_eq!(target(&download[0]), "/blob?signature=mock");
    assert_eq!(header_value(&download[0], "authorization"), None);
}

#[tokio::test]
async fn selected_library_continuations_are_bound_to_drive_and_parent() {
    let mock = Mock::bind().await;
    let tokens = Tokens::default();
    let client = mock.client(&tokens, 4096);
    let selected = client.for_drive_id("b!library").unwrap();
    let origin = mock.origin();
    let invalid = [
        format!("{origin}/v1.0/drives/b!other/items/disk!root/children"),
        format!("{origin}/v1.0/me/drive/items/disk!root/children"),
        format!("{origin}/v1.0/drives/b!library/items/other-folder/children"),
    ];
    let server = mock.serve(
        invalid
            .iter()
            .map(|link| json(&format!(r#"{{"value":[],"@odata.nextLink":"{link}"}}"#)))
            .collect(),
    );
    for (i, link) in invalid.iter().enumerate() {
        // Reject on receipt, and also before asking for a token on caller-supplied URLs.
        for cursor in [None, Some(link.as_str())] {
            assert_eq!(
                selected.children("disk!root", cursor).await.err(),
                Some(GraphError::InvalidNextLink)
            );
        }
        assert_eq!(tokens.calls(), i + 1);
    }
    let library_link = format!("{origin}/v1.0/drives/b!library/items/disk!root/children");
    assert_eq!(
        client
            .children("disk!root", Some(&library_link))
            .await
            .err(),
        Some(GraphError::InvalidNextLink)
    );
    assert_eq!(tokens.calls(), invalid.len());
    server.await.unwrap();
}

#[tokio::test]
async fn rejects_untrusted_server_and_caller_continuations_before_bearer_dispatch() {
    let mock = Mock::bind().await;
    let tokens = Tokens::default();
    let adapter = mock.adapter(&tokens, 4096);
    let other = Mock::bind().await;
    let host = mock.addr();
    let invalid = [
        format!("{}/v1.0/me/drive/root?secret=next", other.origin()),
        format!(
            "{}/v1.0/me/drive/items/other-folder/children?skiptoken=next",
            mock.origin()
        ),
        format!("https://{host}/v1.0/me/drive/root"),
        format!("http://@{host}/v1.0/me/drive/root"),
        format!("http://{host}/v1.0/me/drive/root#fragment"),
        format!("http://{host}/v1.00/me/drive/root"),
        format!("http://{host}/v1.0/../beta/me/drive/root"),
        format!("http://{host}/v1.0/%2e%2e%2fbeta/me/drive/root"),
        format!("http://{host}/v1.0/%252e%252e/beta/me/drive/root"),
        format!("http://{host}/v1.0/%5cme/drive/root"),
        "/v1.0/me/drive/root".into(),
    ];
    let server = mock.serve(
        invalid
            .iter()
            .map(|link| json(&format!(r#"{{"value":[],"@odata.nextLink":"{link}"}}"#)))
            .collect(),
    );
    let dir = object("disk!root");
    for (i, link) in invalid.into_iter().enumerate() {
        graph_error(
            adapter.list_names(&dir, None).await,
            GraphError::InvalidNextLink,
        );
        graph_error(
            adapter.list_names(&dir, Some(ListCursor(link))).await,
            GraphError::InvalidNextLink,
        );
        assert_eq!(tokens.calls(), i + 1);
    }
    server.await.unwrap();
}

const SITE_ID: &str =
    "team.example,abcdefff-0000-0000-0000-000000000001,00000000-0000-0000-0000-000000000002";
const OTHER_SITE_ID: &str =
    "team.example,abcdefff-0000-0000-0000-000000000001,00000000-0000-0000-0000-000000000003";

fn discovery_reply(row: serde_json::Value, next_link: Option<&str>) -> String {
    json(&serde_json::json!({"value": [row], "@odata.nextLink": next_link}).to_string())
}

#[tokio::test]
async fn discovers_sharepoint_sites_and_libraries_one_page_at_a_time() {
    let mock = Mock::bind().await;
    let tokens = Tokens::default();
    let client = mock
        .client(&tokens, 4096)
        .for_drive_id("b!library")
        .unwrap();
    let search_page_two = "/v1.0/sites?$skiptoken=a%2fb+Y%3D&x=1&x=%2F";
    let drive_page_two = format!(
        "/v1.0/sites/{}/drives?$skiptoken=two%2B",
        SITE_ID.replace(',', "%2C")
    );
    let next_search = format!("{}{search_page_two}", mock.origin());
    let next_drive = format!("{}{drive_page_two}", mock.origin());
    let server = mock.serve(vec![
        discovery_reply(serde_json::json!({"id": SITE_ID, "name": "Photos / 写真", "webUrl": "https://team.example/sites/photos"}), Some(&next_search)),
        discovery_reply(serde_json::json!({"id": OTHER_SITE_ID, "name": "Archives", "webUrl": "https://team.example/sites/archives"}), None),
        discovery_reply(serde_json::json!({"id": "b!library-1", "name": "Documents", "driveType": "documentLibrary"}), Some(&next_drive)),
        discovery_reply(serde_json::json!({"id": "b!library_2", "name": "Media"}), None),
    ]);

    let search = "雪 + #/ &search=*?";
    let sites = client.search_sites(search, None).await.unwrap();
    assert_eq!(sites.items.len(), 1);
    assert_eq!(sites.items[0].id, SITE_ID);
    assert_eq!(sites.items[0].name, "Photos / 写真");
    assert_eq!(sites.items[0].web_url, "https://team.example/sites/photos");
    assert_eq!(sites.next_link.as_deref(), Some(next_search.as_str()));
    assert_eq!(tokens.calls(), 1);
    let more_sites = client
        .search_sites(search, sites.next_link.as_deref())
        .await
        .unwrap();
    assert_eq!(more_sites.items[0].id, OTHER_SITE_ID);
    assert!(more_sites.next_link.is_none());

    let id = &sites.items[0].id;
    let drives = client.list_site_drives(id, None).await.unwrap();
    assert_eq!(drives.items.len(), 1);
    assert_eq!(drives.items[0].id, "b!library-1");
    assert_eq!(drives.items[0].name, "Documents");
    assert_eq!(drives.next_link.as_deref(), Some(next_drive.as_str()));
    assert_eq!(tokens.calls(), 3);
    let more_drives = client
        .list_site_drives(id, drives.next_link.as_deref())
        .await
        .unwrap();
    assert_eq!(more_drives.items[0].id, "b!library_2");
    assert!(more_drives.next_link.is_none());

    let requests = server.await.unwrap();
    let initial = client.base.join(target(&requests[0])).unwrap();
    assert_eq!(initial.path(), "/v1.0/sites");
    assert_eq!(
        initial.query_pairs().collect::<Vec<_>>(),
        [("search".into(), search.into())]
    );
    assert_eq!(initial.fragment(), None);
    assert_eq!(target(&requests[1]), search_page_two);
    assert_eq!(
        target(&requests[2]),
        format!("/v1.0/sites/{SITE_ID}/drives")
    );
    assert_eq!(target(&requests[3]), drive_page_two);
    assert!(requests
        .iter()
        .all(|r| header_value(r, "authorization") == Some("Bearer mock-graph-token")));
}

#[tokio::test]
async fn sharepoint_discovery_rejects_invalid_ids_and_display_names() {
    let mock = Mock::bind().await;
    let tokens = Tokens::default();
    let client = mock.client(&tokens, 4096);
    assert_eq!(
        client.search_sites(" ", None).await.err(),
        Some(GraphError::EmptySiteSearch)
    );
    let invalid_sites = [
        "".to_owned(),
        "root".into(),
        "team.example:/sites/photos".into(),
        SITE_ID.replace("team.example", "team%2fexample"),
        SITE_ID.replace("abcdefff", "abcd0ffg"),
        format!("{SITE_ID},extra"),
    ];
    for id in &invalid_sites {
        assert_eq!(
            client.list_site_drives(id, None).await.err(),
            Some(GraphError::InvalidSite)
        );
    }
    assert_eq!(tokens.calls(), 0);

    let invalid_libraries = [
        "",
        ".",
        "..",
        "folder/child",
        "folder\\child",
        "drive:selector",
        "line\nbreak",
    ];
    for id in invalid_libraries {
        assert_eq!(
            client.for_drive_id(id).err(),
            Some(GraphError::InvalidLibrary)
        );
    }
    for name in [" ", "line\nbreak"] {
        assert_eq!(
            OneDriveAdapter::for_library(
                &client,
                BackendId("library".into()),
                &DocumentLibrary {
                    id: "b!library".into(),
                    name: name.into()
                },
            )
            .err(),
            Some(GraphError::InvalidLibrary)
        );
    }
    assert_eq!(tokens.calls(), 0);
    let server = mock.serve(
        invalid_sites
            .iter()
            .map(|id| discovery_reply(serde_json::json!({"id": id, "name": "Site", "webUrl": "https://team.example/sites/site"}), None))
            .chain([
                discovery_reply(
                    serde_json::json!({"id": SITE_ID, "name": " ", "webUrl": "https://team.example/sites/site"}),
                    None,
                ),
                discovery_reply(
                    serde_json::json!({"id": SITE_ID, "name": "Site", "webUrl": "http://team.example/sites/site"}),
                    None,
                ),
            ])
            .chain(
                invalid_libraries.iter().map(|id| {
                    discovery_reply(serde_json::json!({"id": id, "name": "Library"}), None)
                }),
            )
            .chain([discovery_reply(
                serde_json::json!({"id": "b!library", "name": "line\nbreak"}),
                None,
            )])
            .collect(),
    );
    for _ in 0..=invalid_sites.len() + 1 {
        assert_eq!(
            client.search_sites("site", None).await.err(),
            Some(GraphError::InvalidSite)
        );
    }
    for _ in 0..=invalid_libraries.len() {
        assert_eq!(
            client.list_site_drives(SITE_ID, None).await.err(),
            Some(GraphError::InvalidLibrary)
        );
    }
    server.await.unwrap();
}

#[tokio::test]
async fn sharepoint_continuations_are_checked_on_receipt_and_before_bearer_dispatch() {
    let mock = Mock::bind().await;
    let other = Mock::bind().await;
    let tokens = Tokens::default();
    let client = mock.client(&tokens, 4096);
    let origin = mock.origin();
    let drive_path = format!("/v1.0/sites/{SITE_ID}/drives");
    let invalid = [
        [
            format!("{}/v1.0/sites", other.origin()),
            format!("{}{drive_path}", other.origin()),
        ],
        [
            format!("{origin}/beta/sites"),
            format!("{origin}/beta/sites/{SITE_ID}/drives"),
        ],
        [
            format!("{origin}{drive_path}"),
            format!("{origin}/v1.0/sites"),
        ],
        [
            format!("{origin}/v1.0/sites/"),
            format!("{origin}/v1.0/sites/{OTHER_SITE_ID}/drives"),
        ],
        [
            format!("{origin}/v1.0/sites%2f"),
            format!("{origin}/v1.0/sites/{SITE_ID}%2fdrives"),
        ],
    ];
    let server = mock.serve(
        invalid
            .iter()
            .flatten()
            .map(|link| {
                json(&serde_json::json!({"value": [], "@odata.nextLink": link}).to_string())
            })
            .collect(),
    );
    for (i, [search_link, drive_link]) in invalid.iter().enumerate() {
        for cursor in [None, Some(search_link.as_str())] {
            assert_eq!(
                client.search_sites("site", cursor).await.err(),
                Some(GraphError::InvalidNextLink)
            );
        }
        for cursor in [None, Some(drive_link.as_str())] {
            assert_eq!(
                client.list_site_drives(SITE_ID, cursor).await.err(),
                Some(GraphError::InvalidNextLink)
            );
        }
        assert_eq!(tokens.calls(), 2 * (i + 1));
    }
    server.await.unwrap();
}

#[tokio::test]
async fn sharepoint_discovery_retains_the_json_response_limit() {
    let mock = Mock::bind().await;
    let client = mock.client(&Tokens::default(), 32);
    let oversized = format!(r#"{{"value":[],"extra":"{}"}}"#, "x".repeat(32));
    let server = mock.serve(vec![json(&oversized), chunked("200 OK", "", &oversized)]);
    assert_eq!(
        client.search_sites("site", None).await.err(),
        Some(GraphError::JsonTooLarge)
    );
    assert_eq!(
        client.list_site_drives(SITE_ID, None).await.err(),
        Some(GraphError::JsonTooLarge)
    );
    server.await.unwrap();
}

#[tokio::test]
async fn metadata_is_l1_and_checked_against_the_requested_identity() {
    let mock = Mock::bind().await;
    let tokens = Tokens::default();
    let adapter = mock.adapter(&tokens, 4096);
    let mut metadata: serde_json::Value = serde_json::from_str(FILE).unwrap();
    metadata["size"] = 12.into();
    metadata["eTag"] = r#""revision-1""#.into();
    metadata["lastModifiedDateTime"] = "1970-01-01T00:00:01.25Z".into();
    metadata["createdDateTime"] = "1970-01-01T01:00:00+01:00".into();
    let metadata = metadata.to_string();
    let server = mock.serve(vec![
        json(&metadata),
        json(ROOT),
        json(&metadata.replace("disk!file", "disk!wrong")),
        json(&metadata.replace("1970-01-01T00:00:01.25Z", "invalid-date")),
        json(&metadata.replace("\"size\":12", "\"size\":-12")),
        json(&metadata.replace("image/example", "invalid-mime")),
    ]);
    let file = object("disk!file");
    let stat = adapter
        .get_metadata(&file, MetadataLevel::L3)
        .await
        .unwrap();
    assert_eq!(stat.level, MetadataLevel::L1);
    assert!(!stat.is_dir);
    assert_eq!(stat.size, Some(12));
    assert_eq!(stat.etag.as_deref(), Some(r#""revision-1""#));
    assert_eq!(stat.ctime, Some(UNIX_EPOCH));
    assert_eq!(
        stat.mtime,
        SystemTime::UNIX_EPOCH.checked_add(Duration::from_millis(1250))
    );
    assert_eq!(stat.content_type.as_deref(), Some("image/example"));
    assert!(adapter.stat(&object("disk!root")).await.unwrap().is_dir);
    graph_error(adapter.stat(&file).await, GraphError::InvalidItem);
    graph_error(adapter.stat(&file).await, GraphError::InvalidItem);
    graph_error(adapter.stat(&file).await, GraphError::InvalidJson);
    graph_error(adapter.stat(&file).await, GraphError::InvalidItem);
    for id in ["", "..", "item/children", "item\\children", "line\nbreak"] {
        graph_error(adapter.stat(&object(id)).await, GraphError::InvalidItem);
    }
    let mut wrong_backend = file;
    wrong_backend.key.backend_id = BackendId("other".into());
    graph_error(
        adapter.get_stable_id(&wrong_backend).await,
        GraphError::InvalidItem,
    );
    assert_eq!(tokens.calls(), 6);
    let requests = server.await.unwrap();
    let stat_target = target(&requests[0]);
    assert!(stat_target.starts_with("/v1.0/me/drive/items/disk!file?"));
    assert!(stat_target.ends_with("%2CeTag"));
}

#[tokio::test]
async fn streams_full_and_range_reads_without_a_bearer_on_the_download_host() {
    let graph = Mock::bind().await;
    let download = Mock::bind().await;
    let tokens = Tokens::default();
    let adapter = graph.adapter(&tokens, 4096);
    let location = format!("{}/blob?signature=mock%2burl", download.origin());
    let graph = graph.serve(vec![redirect(&location); 3]);
    let download = download.serve(vec![
        reply("200 OK", "", "abcdef"),
        reply(
            "206 Partial Content",
            "Content-Range: bytes 1-3/6\r\n",
            "bcd",
        ),
        chunked(
            "206 Partial Content",
            "Content-Range: bytes 4-5/6\r\n",
            "ef",
        ),
    ]);
    let file = object("disk!file");
    let cases = [
        (None, "abcdef", None, None),
        (
            Some(ByteRange {
                offset: 1,
                length: Some(3),
            }),
            "bcd",
            Some(1),
            Some("bytes=1-3"),
        ),
        (
            Some(ByteRange {
                offset: 4,
                length: None,
            }),
            "ef",
            Some(4),
            Some("bytes=4-"),
        ),
    ];
    for (range, expected_body, offset, _) in &cases {
        let mut read = adapter.read(&file, range.clone()).await.unwrap();
        assert_eq!(read.content_length, Some(expected_body.len() as u64));
        assert_eq!(read.content_range.as_ref().map(|r| r.offset), *offset);
        assert_eq!(
            read.content_range.and_then(|r| r.length),
            offset.map(|_| expected_body.len() as u64)
        );
        let mut body = String::new();
        read.stream.read_to_string(&mut body).await.unwrap();
        assert_eq!(&body, expected_body);
    }
    for request in graph.await.unwrap() {
        assert_eq!(target(&request), "/v1.0/me/drive/items/disk!file/content");
        assert_eq!(
            header_value(&request, "authorization"),
            Some("Bearer mock-graph-token")
        );
        assert_eq!(header_value(&request, "range"), None);
    }
    for (request, (_, _, _, range_header)) in download.await.unwrap().iter().zip(cases) {
        assert_eq!(target(request), "/blob?signature=mock%2burl");
        assert_eq!(header_value(request, "authorization"), None);
        assert_eq!(header_value(request, "referer"), None);
        assert_eq!(header_value(request, "range"), range_header);
    }
    assert_eq!(tokens.calls(), 3);
}

#[tokio::test]
async fn rejects_ignored_range_wrong_spans_and_invalid_body_lengths() {
    let graph = Mock::bind().await;
    let download = Mock::bind().await;
    let tokens = Tokens::default();
    let adapter = graph.adapter(&tokens, 4096);
    let span = "Content-Range: bytes 1-3/6\r\n";
    let partial = "206 Partial Content";
    let invalid = [
        reply("200 OK", "", "abcdef"),
        reply(partial, "", "bcd"),
        reply(partial, "Content-Range: bytes 0-2/6\r\n", "abc"),
        reply(partial, "Content-Range: bytes 1-2/6\r\n", "bc"),
        reply(partial, "Content-Range: bytes 1-3/3\r\n", "bcd"),
        reply(partial, &span.repeat(2), "bcd"),
        reply(partial, span, "bc"),
        reply(partial, &format!("{span}Content-Encoding: gzip\r\n"), "bcd"),
    ];
    let location = format!("{}/signed-download", download.origin());
    let redirects = graph.serve(vec![redirect(&location); invalid.len() + 2]);
    let count = invalid.len();
    let bodies = download.serve(
        invalid
            .into_iter()
            .chain([chunked(partial, span, "bc"), chunked(partial, span, "bcde")])
            .collect(),
    );
    let file = object("disk!file");
    let range = Some(ByteRange {
        offset: 1,
        length: Some(3),
    });
    for _ in 0..count {
        graph_error(
            adapter.read(&file, range.clone()).await,
            GraphError::InvalidDownload,
        );
    }
    for _ in 0..2 {
        let mut read = adapter.read(&file, range.clone()).await.unwrap();
        let error = read.stream.read_to_end(&mut Vec::new()).await.unwrap_err();
        assert_eq!(
            error.get_ref().unwrap().downcast_ref::<GraphError>(),
            Some(&GraphError::InvalidDownload)
        );
    }
    for (offset, length) in [(0, 0), (u64::MAX, 2)] {
        graph_error(
            adapter
                .read(
                    &file,
                    Some(ByteRange {
                        offset,
                        length: Some(length),
                    }),
                )
                .await,
            GraphError::InvalidRange,
        );
    }
    assert_eq!(tokens.calls(), count + 2);
    redirects.await.unwrap();
    bodies.await.unwrap();
}

#[tokio::test]
async fn rejects_unsafe_or_ambiguous_download_locations_and_does_not_follow_a_second_redirect() {
    let graph = Mock::bind().await;
    let download = Mock::bind().await;
    let tokens = Tokens::default();
    let adapter = graph.adapter(&tokens, 4096);
    let valid = format!("{}/file", download.origin());
    let invalid = [
        reply("302 Found", "", ""),
        redirect("/relative"),
        redirect("https://mock-user@mock-download.invalid/file"),
        redirect("https://mock-download.invalid/file#fragment"),
        redirect("http://mock-download.invalid/file"),
        reply(
            "302 Found",
            &format!("Location: {valid}\r\nLocation: {valid}\r\n"),
            "",
        ),
    ];
    let count = invalid.len();
    let graph = graph.serve(invalid.into_iter().chain([redirect(&valid)]).collect());
    // If the client follows this, it would return a transport error, not the 302 status.
    let download = download.serve(vec![redirect(&valid)]);
    for _ in 0..count {
        graph_error(
            adapter.read(&object("disk!file"), None).await,
            GraphError::InvalidDownloadLocation,
        );
    }
    graph_error(
        adapter.read(&object("disk!file"), None).await,
        GraphError::DownloadStatus(StatusCode::FOUND),
    );
    assert_eq!(tokens.calls(), count + 1);
    graph.await.unwrap();
    download.await.unwrap();
}

#[tokio::test]
async fn bounds_json_validates_items_and_redacts_graph_and_download_errors() {
    let graph = Mock::bind().await;
    let download = Mock::bind().await;
    let tokens = Tokens::default();
    let adapter = graph.adapter(&tokens, 80);
    let signed_url = format!("{}/download?signature=mock-secret", download.origin());
    let body = format!("mock-error-body {signed_url} {TOKEN}");
    let oversized = "x".repeat(81);
    let graph = graph.serve(vec![
        json("{oops"),
        json(&oversized),
        chunked("200 OK", "", &oversized),
        json(r#"{"id":"bad/id","name":"root","folder":{}}"#),
        json(r#"{"id":"id","name":"bad/name","folder":{}}"#),
        json(ROOT),
        json(FILE),
        reply("401 Unauthorized", "", &body),
        reply(
            "503 Service Unavailable",
            &format!("Location: {signed_url}\r\n"),
            &body,
        ),
        redirect(&signed_url),
    ]);
    let download = download.serve(vec![reply("503 Service Unavailable", "", &body)]);
    for expected in [
        GraphError::InvalidJson,
        GraphError::JsonTooLarge,
        GraphError::JsonTooLarge,
        GraphError::InvalidItem,
        GraphError::InvalidItem,
    ] {
        graph_error(adapter.root().await, expected);
    }
    adapter.root().await.unwrap();
    graph_error(adapter.root().await, GraphError::InvalidItem); // Not a folder.
    let unauth = adapter.root().await.unwrap_err();
    assert!(matches!(&unauth, BackendError::Auth(_)));
    assert_eq!(
        unauth.to_string(),
        "authentication error: Microsoft Graph returned HTTP 401"
    );
    graph_error(
        adapter.root().await,
        GraphError::Status(StatusCode::SERVICE_UNAVAILABLE),
    );
    graph_error(
        adapter.read(&object("disk!file"), None).await,
        GraphError::DownloadStatus(StatusCode::SERVICE_UNAVAILABLE),
    );
    graph.await.unwrap();
    download.await.unwrap();
}

#[tokio::test]
async fn reports_supported_capabilities_and_rejects_unknown_length_without_reading() {
    let graph = Mock::bind().await;
    let tokens = Tokens::default();
    let adapter = graph.adapter(&tokens, 4096);
    let caps = adapter.capabilities();
    assert!(caps.can_range_read);
    assert!(caps.can_rename && caps.can_permanently_delete && caps.can_trash);
    assert!(!(caps.can_range_write || caps.can_clone || caps.can_server_side_copy));
    let (_writer, reader) = tokio::io::duplex(8);
    let result = timeout(
        DEADLINE,
        adapter.write_from_reader(
            &object("disk!file"),
            Box::pin(reader),
            None,
            ConflictResolution::Overwrite,
        ),
    )
    .await
    .expect("unknown-length write must not consume the source");
    assert!(matches!(result, Err(BackendError::Unsupported { .. })));
    assert_eq!(tokens.calls(), 0);
}

#[path = "write_tests.rs"]
mod write_tests;

fn tile_hint() -> iris_core_domain::types::thumbnail::ThumbnailHint {
    iris_core_domain::types::thumbnail::ThumbnailHint {
        max_dimension: 128,
        preferred_formats: vec![],
    }
}

fn medium(host: &Mock) -> String {
    json(&format!(
        r#"{{"value":[{{"medium":{{"url":"{}/tile?signature=private"}}}}]}}"#,
        host.origin()
    ))
}

#[tokio::test]
async fn thumbnail_routes_and_separates_authorization() {
    for route in ["me/drive", "drives/b!team"] {
        let graph = Mock::bind().await;
        let host = Mock::bind().await;
        let tokens = Tokens::default();
        let mut client = graph.client(&tokens, 4096);
        if route.starts_with("drives") {
            client = client.for_drive_id("b!team").unwrap();
        }
        let adapter = OneDriveAdapter::new(client, BackendId("test-drive".into()));
        assert!(adapter.capabilities().can_direct_thumbnail);
        let mut preview = tile_hint();
        preview.max_dimension = 1280;
        assert!(matches!(
            adapter.get_thumbnail(&object("disk!file"), preview).await,
            Err(BackendError::Unsupported { .. })
        ));
        assert_eq!(tokens.calls(), 0);
        let server = graph.serve(vec![medium(&host)]);
        let image = host.serve(vec![reply("200 OK", "", "opaque bytes")]);
        let result = adapter
            .get_thumbnail(&object("disk!file"), tile_hint())
            .await
            .unwrap();
        assert_eq!(result, b"opaque bytes");
        let request = &server.await.unwrap()[0];
        assert_eq!(
            target(request),
            format!("/v1.0/{route}/items/disk!file/thumbnails?select=medium")
        );
        assert_eq!(
            header_value(request, "authorization"),
            Some("Bearer mock-graph-token")
        );
        let request = &image.await.unwrap()[0];
        assert_eq!(header_value(request, "authorization"), None);
        assert_eq!(header_value(request, "accept-encoding"), Some("identity"));
        assert_eq!(tokens.calls(), 1);
    }
}

#[tokio::test]
async fn thumbnail_fallback_only_for_missing_renditions() {
    let graph = Mock::bind().await;
    let host = Mock::bind().await;
    let adapter = graph.adapter(&Tokens::default(), 4096);
    let server = graph.serve(vec![
        json(r#"{"value":[]}"#),
        reply("404 Missing", "", ""),
        reply("429 Busy", "", ""),
        medium(&host),
        medium(&host),
        medium(&host),
    ]);
    let images = host.serve(vec![
        redirect("https://invalid.example/private"),
        chunked("200 OK", "", &"x".repeat(1025)),
        reply("401 Unauthorized", "", ""),
    ]);
    for missing in [true, true, false, false, false, false] {
        let error = adapter
            .get_thumbnail(&object("disk!file"), tile_hint())
            .await
            .unwrap_err();
        assert!(!format!("{error:?} {error}").contains("private"));
        assert_eq!(matches!(error, BackendError::Unsupported { .. }), missing);
    }
    server.await.unwrap();
    images.await.unwrap();
}
