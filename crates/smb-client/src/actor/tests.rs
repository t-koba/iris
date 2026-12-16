use super::*;
use crate::test_support::*;
use crate::transport::DirectTcpTransport;
use tokio::io::duplex;

mod authentication;
mod lifecycle;
mod responses;

async fn request_with_single_server_response(
    respond: impl FnOnce(Smb2Header, Vec<u8>) -> Vec<Vec<u8>> + Send + 'static,
    signing_key: Vec<u8>,
) -> Result<SmbResponse, SmbConnectionError> {
    let server_key = signing_key.clone();
    let (client, server) = duplex(4096);
    let actor = SmbConnectionActor::spawn(client);
    let server_task = tokio::spawn(async move {
        let mut transport = DirectTcpTransport::new(server);
        let request = transport.recv_packet().await.expect("request");
        let header = Smb2Header::decode(&request).expect("header");
        for packet in respond(header, server_key) {
            transport.send_packet(&packet).await.expect("response");
        }
    });
    actor
        .set_signing_key(SmbSigningKey::hmac_sha256(signing_key))
        .await
        .expect("signing key");
    let result = actor.request(Smb2Command::Write, b"payload".to_vec()).await;
    server_task.await.expect("server task");
    result
}
