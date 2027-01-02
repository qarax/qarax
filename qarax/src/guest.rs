//! qarax's end of the guest agent protocol ([`guest_protocol`]): calls to the
//! guest agent of a VM, through its node, which passes the bytes along.

use std::fmt::Display;
use std::time::Duration;

use axum::body::Bytes;
use futures::{Stream, StreamExt};
use guest_protocol::{
    self as proto, ErrorKind, ErrorReply, FileInfo, Frame, FrameDecoder, FrameKind, Op,
};
use serde::de::DeserializeOwned;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::io::{ReaderStream, StreamReader};
use uuid::Uuid;

use crate::errors::Error;
use crate::grpc_client::{NodeClient, node::GuestCallOutput};

/// How long a call may go with no bytes passing, past the wait it asks the
/// agent for.
const IDLE_MARGIN: Duration = Duration::from_secs(30);
/// The agent sends the caller of a followed log or a connection an empty frame
/// at least this often.
const KEEPALIVE: Duration = Duration::from_secs(10);

/// A VM whose guest agent qarax calls, and the node that runs it.
pub struct Guest {
    pub vm_id: Uuid,
    pub node: NodeClient,
}

impl Guest {
    /// Ask the agent for `op`, which may take it up to `wait`, and return its
    /// reply.
    pub async fn call<T: DeserializeOwned>(&self, op: Op, wait: Duration) -> Result<T, Error> {
        let mut answer = self.open(op, futures::stream::empty(), wait).await?;
        answer.reply().await
    }

    /// Read a process's output as `read` asks: where it starts, then the
    /// output as it comes.
    pub async fn output(
        &self,
        read: proto::ReadOutput,
    ) -> Result<
        (
            proto::OutputStart,
            impl Stream<Item = Result<Bytes, std::io::Error>> + use<>,
        ),
        Error,
    > {
        self.streamed(Op::Output(read), futures::stream::empty(), KEEPALIVE)
            .await
    }

    /// Read a regular file: what it is, then its bytes as they come.
    pub async fn read_file(
        &self,
        path: String,
    ) -> Result<
        (
            FileInfo,
            impl Stream<Item = Result<Bytes, std::io::Error>> + use<>,
        ),
        Error,
    > {
        self.streamed(
            Op::ReadFile(proto::FilePath { path }),
            futures::stream::empty(),
            Duration::ZERO,
        )
        .await
    }

    /// Connect to TCP port `port` on the guest's loopback. A connection the
    /// guest breaks off fails a read, rather than end as one the server there
    /// closed.
    pub async fn connect(
        &self,
        port: u16,
    ) -> Result<impl AsyncRead + AsyncWrite + Send + Unpin + use<>, Error> {
        let (writer, written) = tokio::io::duplex(proto::MAX_DATA_FRAME);
        let frames = ReaderStream::with_capacity(written, proto::MAX_DATA_FRAME)
            .map(|bytes| {
                let bytes = bytes.expect("reading from memory");
                proto::encode_frame(FrameKind::Data, &bytes)
            })
            .chain(futures::stream::once(async {
                proto::encode_frame(FrameKind::End, b"")
            }));
        let ((), bytes) = self
            .streamed(Op::Connect(proto::Connect { port }), frames, KEEPALIVE)
            .await?;
        Ok(tokio::io::join(StreamReader::new(Box::pin(bytes)), writer))
    }

    /// Write `bytes` to a file as `write` asks. The file takes its place once
    /// `bytes` ends; if `bytes` fails first, the call ends and the file stays
    /// as it was.
    pub async fn write_file<E: Display>(
        &self,
        write: proto::WriteFile,
        bytes: impl Stream<Item = Result<Bytes, E>> + Send + 'static,
    ) -> Result<FileInfo, Error> {
        let (failed, why) = tokio::sync::oneshot::channel::<String>();
        let frames =
            futures::stream::unfold(Some((Box::pin(bytes), failed)), |sending| async move {
                let (mut bytes, failed) = sending?;
                match bytes.next().await {
                    Some(Ok(chunk)) => {
                        let mut frames = Vec::with_capacity(chunk.len() + 64);
                        proto::write_data(&mut frames, &chunk).expect("writing to a Vec");
                        Some((frames, Some((bytes, failed))))
                    }
                    Some(Err(e)) => {
                        let _ = failed.send(e.to_string());
                        None
                    }
                    None => Some((proto::encode_frame(FrameKind::End, b""), None)),
                }
            });
        let call = async {
            let mut answer = self
                .open(Op::WriteFile(write), frames, Duration::ZERO)
                .await?;
            answer.reply().await
        };
        tokio::select! {
            reply = call => reply,
            // Dropping the call ends it, and the agent drops what it got.
            Ok(why) = why => Err(Error::UnprocessableEntity(format!(
                "reading the file to write: {why}"
            ))),
        }
    }

    /// Ask the agent for `op`, sending `more` after its request, whose reply
    /// comes before bytes: the reply, then the bytes as they come, to the
    /// agent's end frame.
    async fn streamed<T: DeserializeOwned, M: Stream<Item = Vec<u8>> + Send + 'static>(
        &self,
        op: Op,
        more: M,
        wait: Duration,
    ) -> Result<
        (
            T,
            impl Stream<Item = Result<Bytes, std::io::Error>> + use<T, M>,
        ),
        Error,
    > {
        let mut answer = self.open(op, more, wait).await?;
        let reply = answer.reply().await?;
        let bytes = futures::stream::unfold(Some(answer), |answer| async move {
            let mut answer = answer?;
            loop {
                let item = match answer.next().await {
                    // Empty: a keepalive, for the node.
                    Ok(Some(Frame {
                        kind: FrameKind::Data,
                        payload,
                    })) if payload.is_empty() => continue,
                    Ok(Some(Frame {
                        kind: FrameKind::Data,
                        payload,
                    })) => Ok(Bytes::from(payload)),
                    Ok(Some(Frame {
                        kind: FrameKind::End,
                        ..
                    })) => return None,
                    Ok(Some(Frame {
                        kind: FrameKind::Error,
                        payload,
                    })) => Err(std::io::Error::other(agent_error(&payload).to_string())),
                    Ok(Some(frame)) => Err(std::io::Error::other(format!(
                        "the guest agent sent a {:?} frame among the bytes",
                        frame.kind
                    ))),
                    Ok(None) => Err(std::io::Error::other(
                        "the guest agent ended the bytes early",
                    )),
                    Err(e) => Err(std::io::Error::other(e.to_string())),
                };
                let next = item.is_ok().then_some(answer);
                return Some((item, next));
            }
        });
        Ok((reply, bytes))
    }

    /// Open a call for `op`, sending `more` after its request.
    async fn open(
        &self,
        op: Op,
        more: impl Stream<Item = Vec<u8>> + Send + 'static,
        wait: Duration,
    ) -> Result<Answer, Error> {
        let line = op.to_line();
        let input = futures::stream::once(async move { line }).chain(more);
        let stream = self
            .node
            .guest_call(self.vm_id, input, wait + IDLE_MARGIN)
            .await
            .map_err(|status| refusal(*status))?;
        Ok(Answer {
            stream,
            decoder: FrameDecoder::default(),
        })
    }
}

/// The agent's answer to a call, frame by frame.
struct Answer {
    stream: tonic::Streaming<GuestCallOutput>,
    decoder: FrameDecoder,
}

impl Answer {
    async fn next(&mut self) -> Result<Option<Frame>, Error> {
        loop {
            match self.decoder.next_frame() {
                Ok(Some(frame)) => return Ok(Some(frame)),
                Ok(None) => {}
                Err(e) => {
                    return Err(Error::BadGateway(format!("the guest agent's answer: {e}")));
                }
            }
            match self.stream.message().await {
                Ok(Some(chunk)) => self.decoder.push(&chunk.data),
                Ok(None) if self.decoder.is_empty() => return Ok(None),
                Ok(None) => {
                    return Err(Error::BadGateway(
                        "the guest agent's answer ends mid-frame".into(),
                    ));
                }
                Err(status) => return Err(failure(status)),
            }
        }
    }

    /// The answer's first frame: the reply to the call, or why it failed.
    async fn reply<T: DeserializeOwned>(&mut self) -> Result<T, Error> {
        match self.next().await? {
            Some(Frame {
                kind: FrameKind::Reply,
                payload,
            }) => serde_json::from_slice(&payload)
                .map_err(|e| Error::BadGateway(format!("the guest agent's reply: {e}"))),
            Some(Frame {
                kind: FrameKind::Error,
                payload,
            }) => Err(agent_error(&payload)),
            Some(frame) => Err(Error::BadGateway(format!(
                "the guest agent answered with a {:?} frame",
                frame.kind
            ))),
            None => Err(Error::BadGateway(
                "the guest agent closed the call without answering".into(),
            )),
        }
    }
}

/// Why the node refused to open a call. Nothing reached the agent then (the
/// node answers once the agent takes the connection), so the call may be
/// made again.
fn refusal(status: tonic::Status) -> Error {
    let message = status.message().to_string();
    match status.code() {
        // The node doesn't run the VM, or it doesn't run.
        tonic::Code::NotFound | tonic::Code::FailedPrecondition => Error::Conflict(message),
        // The agent isn't listening yet, as while its VM boots, or the node
        // can't be reached.
        tonic::Code::Unavailable => Error::ServiceUnavailable(message),
        tonic::Code::DeadlineExceeded => Error::GatewayTimeout(message),
        _ => Error::BadGateway(message),
    }
}

/// Why an open call failed: the agent may have acted on it.
fn failure(status: tonic::Status) -> Error {
    let message = status.message().to_string();
    match status.code() {
        tonic::Code::DeadlineExceeded => Error::GatewayTimeout(message),
        _ => Error::BadGateway(message),
    }
}

fn agent_error(payload: &[u8]) -> Error {
    let Ok(reply) = serde_json::from_slice::<ErrorReply>(payload) else {
        return Error::BadGateway("the guest agent's error is not JSON".into());
    };
    match reply.kind {
        ErrorKind::Invalid => Error::UnprocessableEntity(reply.message),
        ErrorKind::NotFound => Error::NotFound,
        ErrorKind::Evicted => Error::Gone(reply.message),
        ErrorKind::Busy => Error::TooManyRequests(reply.message),
        ErrorKind::Refused => Error::Conflict(reply.message),
        ErrorKind::Internal => Error::BadGateway(reply.message),
    }
}
