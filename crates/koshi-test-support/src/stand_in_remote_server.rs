//! A TLS server on a loopback port that stands in for a koshi server: it
//! answers each client frame it reads with the next frame of a script.

use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

use koshi_ipc::remote_wire::{RemoteClientFrame, RemoteServerFrame};
use koshi_ipc::tls;
use koshi_ipc::transport::build_frame_halves;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ServerConfig, ServerConnection};

/// How long the TLS handshake of a connection may take, and how long the close
/// after the last answer waits for the client to close.
pub const STAND_IN_WAIT_DURATION: Duration = Duration::from_secs(20);

/// Start a TLS server on a loopback port that presents a certificate made for
/// this call, and serve every connection it accepts, one after another, on a
/// thread of its own. For each frame of `answer_frames`, in order, the thread
/// reads one client frame, then sends that answer frame. A connection ends
/// after the last answer, or at the first handshake, read or write that fails,
/// and the thread then accepts the next one. After the last answer, a thread
/// of the connection's own closes it with
/// [`tls::close_tcp_stream_after_last_frame`], waiting at most
/// [`STAND_IN_WAIT_DURATION`] for the client to close. The thread ends when an accept
/// fails.
///
/// Returns the server's address and the fingerprint of its certificate.
pub fn spawn_stand_in_remote_server(answer_frames: Vec<RemoteServerFrame>) -> (String, String) {
    spawn_scripted_remote_server(std::iter::repeat(answer_frames))
}

/// Start a TLS server on a loopback port as [`spawn_stand_in_remote_server`]
/// does, and answer the connection it accepts at position `N` with the answer
/// frames at position `N` of `answer_frames_by_connection`. The thread ends
/// after the last list, or when an accept fails.
///
/// Example — `vec![vec![Welcome], vec![Refused]].into_iter()` answers the
/// first Hello with `Welcome` and the second with `Refused`.
///
/// Returns the server's address and the fingerprint of its certificate.
pub fn spawn_scripted_remote_server(
    answer_frames_by_connection: impl Iterator<Item = Vec<RemoteServerFrame>> + Send + 'static,
) -> (String, String) {
    spawn_recording_remote_server(answer_frames_by_connection, std::sync::mpsc::channel().0)
}

/// [`spawn_scripted_remote_server`], and each client frame it reads goes to
/// `client_frames_sender`.
pub fn spawn_recording_remote_server(
    answer_frames_by_connection: impl Iterator<Item = Vec<RemoteServerFrame>> + Send + 'static,
    client_frames_sender: std::sync::mpsc::Sender<RemoteClientFrame>,
) -> (String, String) {
    let generated_certificate = rcgen::generate_simple_self_signed(vec!["koshi".to_string()])
        .expect("the test certificate is generated");
    let certificate_der_bytes = generated_certificate.cert.der().to_vec();
    let certificate_fingerprint = tls::compute_certificate_fingerprint(&certificate_der_bytes);
    let server_config = ServerConfig::builder_with_provider(tls::build_remote_crypto_provider())
        .with_safe_default_protocol_versions()
        .expect("aws-lc-rs supports every default protocol version")
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(certificate_der_bytes)],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
                generated_certificate.signing_key.serialize_der(),
            )),
        )
        .expect("the test certificate is usable");
    let server_listener = TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
    let server_address = server_listener
        .local_addr()
        .expect("the bound loopback address")
        .to_string();

    let server_config = Arc::new(server_config);
    std::thread::spawn(move || {
        for answer_frames in answer_frames_by_connection {
            let Ok((socket, _)) = server_listener.accept() else {
                return;
            };
            serve_stand_in_connection(
                socket,
                &server_config,
                &answer_frames,
                &client_frames_sender,
            );
        }
    });
    (server_address, certificate_fingerprint)
}

/// Run the TLS handshake on `socket` with `server_config`, then, for each frame
/// of `answer_frames` in order, read one client frame and send that answer
/// frame. Returns after the last answer, or at the first handshake, read or
/// write that fails. After the last answer, a thread of its own closes the
/// connection with [`tls::close_tcp_stream_after_last_frame`].
fn serve_stand_in_connection(
    mut socket: TcpStream,
    server_config: &Arc<ServerConfig>,
    answer_frames: &[RemoteServerFrame],
    client_frames_sender: &std::sync::mpsc::Sender<RemoteClientFrame>,
) {
    let mut tls_connection = rustls::Connection::Server(
        ServerConnection::new(Arc::clone(server_config)).expect("the TLS server side starts"),
    );
    let handshake_deadline = Instant::now() + STAND_IN_WAIT_DURATION;
    if tls::run_tls_handshake(&mut tls_connection, &mut socket, handshake_deadline).is_err() {
        return;
    }
    let closing_socket = socket.try_clone().expect("the test socket is duplicated");
    let (tls_reader, tls_writer) =
        tls::split_tls_stream(tls_connection, socket).expect("the TLS stream splits");
    let (mut frame_reader, mut frame_writer) =
        build_frame_halves(Box::new(tls_reader), Box::new(tls_writer));
    for answer_frame in answer_frames {
        let Ok(client_frame) = frame_reader.recv::<RemoteClientFrame>() else {
            return;
        };
        // A test that reads no frames holds no receiver.
        let _ = client_frames_sender.send(client_frame);
        if frame_writer.send(answer_frame).is_err() {
            return;
        }
    }
    std::thread::spawn(move || {
        tls::close_tcp_stream_after_last_frame(&closing_socket, STAND_IN_WAIT_DURATION);
    });
}
