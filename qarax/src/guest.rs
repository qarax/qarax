//! qarax's end of the guest agent protocol ([`guest_protocol`]): calls to the
//! guest agent of a VM, through its node, which passes the bytes along.

use std::time::Duration;

use axum::body::Bytes;
use futures::Stream;
use guest_protocol::{
    self as proto, DecodeError, ErrorKind, ErrorReply, Frame, FrameDecoder, FrameKind, Op, Request,
};
use serde::de::DeserializeOwned;
use uuid::Uuid;

use crate::errors::Error;
use crate::grpc_client::{NodeClient, node::GuestCallOutput};

/// How long a call may go without a byte from the agent, past the wait it
/// asks the agent for.
const IDLE_MARGIN: Duration = Duration::from_secs(30);
/// The agent sends a followed log's caller an empty frame at least this often.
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
        let mut answer = self.open(op, wait).await?;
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
        let mut answer = self.open(Op::Output(read), KEEPALIVE).await?;
        let start = answer.reply().await?;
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
                    Ok(Some(frame)) => Err(std::io::Error::other(format!(
                        "the guest agent sent a {:?} frame mid-output",
                        frame.kind
                    ))),
                    Ok(None) => Err(std::io::Error::other(
                        "the guest agent ended the output early",
                    )),
                    Err(e) => Err(std::io::Error::other(e.to_string())),
                };
                let next = item.is_ok().then_some(answer);
                return Some((item, next));
            }
        });
        Ok((start, bytes))
    }

    async fn open(&self, op: Op, wait: Duration) -> Result<Answer, Error> {
        let stream = self
            .node
            .guest_call(self.vm_id, Request::new(op).to_line(), wait + IDLE_MARGIN)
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
                Err(DecodeError::OldAgent) => {
                    return Err(Error::Conflict(format!(
                        "the guest agent predates protocol {}: {RECREATE}",
                        proto::VERSION
                    )));
                }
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

const RECREATE: &str = "it is older than this qarax: recreate the sandbox, or restart the VM, \
     on a host whose qarax-node is current";

/// Why the node refused to open a call. Nothing reached the agent then (the
/// node answers once the agent takes the connection), so the call may be
/// made again.
fn refusal(status: tonic::Status) -> Error {
    let message = status.message().to_string();
    match status.code() {
        // The node doesn't run the VM, or it doesn't run.
        tonic::Code::NotFound | tonic::Code::FailedPrecondition => Error::Conflict(message),
        // Nodes upgrade separately from the control plane.
        tonic::Code::Unimplemented => Error::Conflict(
            "the VM's node is older than this qarax: upgrade qarax-node on its host".into(),
        ),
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
        ErrorKind::Unsupported => Error::Conflict(format!("{}: {RECREATE}", reply.message)),
        ErrorKind::Internal => Error::BadGateway(reply.message),
    }
}
