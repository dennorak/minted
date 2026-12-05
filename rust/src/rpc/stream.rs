//! Connection-scoped, *unidirectional* byte streams.
//!
//! The local endpoint opens an RpcSink (producer). The remote endpoint accepts
//! its ID as an RpcStream (consumer). Either peer may be a producer.
//! These handles are not serializable Minted Values.

use super::{
	RpcCallError, RpcCallResult,
	peer::{IncomingState, RpcPeer},
};
use std::{
	pin::Pin,
	sync::{Arc, atomic::Ordering},
	task::{Context, Poll},
};
use tokio::{
	io::{AsyncRead, AsyncWrite, AsyncWriteExt, DuplexStream, ReadBuf},
	sync::oneshot,
};

/// Receive bytes from a remote stream producer.
/// A reset/disconnect may appear as EOF; applications must validate expected
/// length/hash before treating a file transfer as complete.
pub struct RpcStream
{
	id:       u64,
	io:       DuplexStream,
	peer:     RpcPeer,
	incoming: Arc<IncomingState>,
}

impl RpcStream
{
	/// Creates a new RpcStream. This is only called by the RpcPeer that accepted the stream.
	pub(super) const fn new(id: u64, io: DuplexStream, peer: RpcPeer, incoming: Arc<IncomingState>) -> Self
	{
		Self { id, io, peer, incoming }
	}
	/// Returns the stream ID. This is useful for logging and for sending the ID
	/// to the remote peer in a separate RPC call.
	pub const fn id(&self) -> u64 { self.id }
}

impl AsyncRead for RpcStream
{
	fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>>
	{
		Pin::new(&mut self.io).poll_read(cx, buf)
	}
}

impl Drop for RpcStream
{
	fn drop(&mut self)
	{
		if !self.incoming.ended.load(Ordering::Acquire)
		{
			self.peer.reset_stream(self.id, false);
		}
	}
}

/// Send bytes into a remote stream consumer.
///
/// Always call `finish()` to half-close and enqueue StreamEnd. Dropping an
/// unfinished sink resets the stream. `finish()` doesn't acknowledge that the
/// receiver has persisted/verified the bytes; use an RPC commit for that.
pub struct RpcSink
{
	id:       u64,
	io:       DuplexStream,
	done:     Option<oneshot::Receiver<RpcCallResult<()>>>,
	peer:     RpcPeer,
	finished: bool,
}

impl RpcSink
{
	pub(crate) const fn new(
		id: u64,
		io: DuplexStream,
		done: oneshot::Receiver<RpcCallResult<()>>,
		peer: RpcPeer,
	) -> Self
	{
		Self {
			id,
			io,
			done: Some(done),
			peer,
			finished: false,
		}
	}
	/// Returns the stream ID. This is useful for logging and for sending the ID
	/// to the remote peer in a separate RPC call.
	pub const fn id(&self) -> u64 { self.id }

	/// Waits until the sender pump has queued all data frames plus StreamEnd.
	/// This is NOT a durable upload acknowledgement.
	pub async fn finish(mut self) -> RpcCallResult<()>
	{
		self.io.shutdown().await.map_err(RpcCallError::from)?;
		let rx = self.done.take().expect("finish called once");
		let result = rx.await.map_err(|_| RpcCallError::ConnectionClosed)?;
		self.finished = result.is_ok();
		result
	}
}

impl AsyncWrite for RpcSink
{
	fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>>
	{
		Pin::new(&mut self.io).poll_write(cx, buf)
	}

	fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>>
	{
		Pin::new(&mut self.io).poll_flush(cx)
	}

	fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>>
	{
		Pin::new(&mut self.io).poll_shutdown(cx)
	}
}

impl Drop for RpcSink
{
	fn drop(&mut self)
	{
		if !self.finished
		{
			self.peer.reset_stream(self.id, true);
		}
	}
}
