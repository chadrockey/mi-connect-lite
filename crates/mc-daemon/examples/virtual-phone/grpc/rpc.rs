use std::io;
use std::time::Duration;

use prost::Message;
use tonic::{
    Request, Streaming,
    client::Grpc,
    codegen::http::uri::PathAndQuery,
    metadata::{Ascii, MetadataValue},
    transport::{Channel, Endpoint},
};
use tonic_prost::ProstCodec;

use super::endpoint::Target;
use super::proto::{Audio, Image, ImageFormat, STEREO, Status};

#[derive(Clone)]
pub(super) struct Client {
    grpc: Grpc<Channel>,
    authorization: MetadataValue<Ascii>,
}

pub(super) fn status(method: &str, error: &tonic::Status) -> io::Error {
    let kind = match error.code() {
        tonic::Code::PermissionDenied | tonic::Code::Unauthenticated => {
            io::ErrorKind::PermissionDenied
        }
        tonic::Code::Unimplemented => io::ErrorKind::Unsupported,
        _ => io::ErrorKind::Other,
    };
    io::Error::new(kind, format!("emulator {method}: {}", error.code()))
}

impl Client {
    pub(super) async fn connect(target: &Target) -> io::Result<Self> {
        let channel = Endpoint::from_shared(format!("http://{}", target.addr))
            .map_err(io::Error::other)?
            .connect_timeout(Duration::from_secs(3))
            .initial_stream_window_size(16 * 1024 * 1024)
            .initial_connection_window_size(32 * 1024 * 1024)
            .tcp_nodelay(true)
            .connect()
            .await
            .map_err(io::Error::other)?;
        Ok(Self {
            grpc: Grpc::new(channel).max_decoding_message_size(64 * 1024 * 1024),
            authorization: target.authorization.clone(),
        })
    }

    async fn request<T>(
        &mut self,
        method: &str,
        body: T,
    ) -> io::Result<(Request<T>, PathAndQuery)> {
        self.grpc.ready().await.map_err(io::Error::other)?;
        let mut request = Request::new(body);
        request
            .metadata_mut()
            .insert("authorization", self.authorization.clone());
        let path = format!("/android.emulation.control.EmulatorController/{method}")
            .parse()
            .map_err(io::Error::other)?;
        Ok((request, path))
    }

    async fn unary<
        T: Message + Send + Sync + 'static,
        R: Message + Default + Send + Sync + 'static,
    >(
        &mut self,
        method: &str,
        body: T,
    ) -> io::Result<R> {
        tokio::time::timeout(Duration::from_secs(3), async {
            let (request, path) = self.request(method, body).await?;
            self.grpc
                .unary(request, path, ProstCodec::default())
                .await
                .map(tonic::Response::into_inner)
                .map_err(|e| status(method, &e))
        })
        .await
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                format!("emulator {method} timed out"),
            )
        })?
    }

    pub(super) async fn send<T: Message + Send + Sync + 'static>(
        &mut self,
        method: &str,
        body: T,
    ) -> io::Result<()> {
        self.unary(method, body).await
    }

    pub(super) async fn screen(&mut self) -> io::Result<Image> {
        let status: Status = self.unary("getStatus", ()).await?;
        if !status.booted {
            return Err(io::Error::other("selected AVD is still booting"));
        }
        self.unary("getScreenshot", ImageFormat::rgba()).await
    }

    async fn stream<
        T: Message + Send + Sync + 'static,
        R: Message + Default + Send + Sync + 'static,
    >(
        &mut self,
        method: &str,
        body: T,
    ) -> io::Result<Streaming<R>> {
        let (request, path) = self.request(method, body).await?;
        self.grpc
            .server_streaming(request, path, ProstCodec::default())
            .await
            .map(tonic::Response::into_inner)
            .map_err(|e| status(method, &e))
    }

    pub(super) async fn video(&mut self) -> io::Result<Streaming<Image>> {
        self.stream("streamScreenshot", ImageFormat::rgba()).await
    }

    pub(super) async fn audio(&mut self) -> io::Result<Streaming<Audio>> {
        self.stream("streamAudio", STEREO).await
    }
}
