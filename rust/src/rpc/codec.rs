//! RPC envelope conversion and protocol-v2 length-prefixed framing.
//!
//! Wire: [u32 BE length][u8 version][u8 kind][payload].
//! Length includes version and kind. Stream data is never Minted-serialized.
//! Protocol v2 is intentionally incompatible with the original v1 framing.

use std::{collections::HashMap, io};

use bytes::Bytes;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::{RpcCallError, RpcError, RpcMessage, RpcProtocolError};
use crate::{Key, Value, Values};

pub const PROTOCOL_VERSION: u8 = 2;
pub const DEFAULT_MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;
pub const DEFAULT_MAX_STREAM_DATA_BYTES: usize = 64 * 1024;

const MESSAGE: u8 = 0x00;
const STREAM_OPEN: u8 = 0x01;
const STREAM_DATA: u8 = 0x02;
const STREAM_END: u8 = 0x03;
const STREAM_RESET: u8 = 0x04;
const STREAM_WINDOW: u8 = 0x05;

#[derive(Debug)]
pub enum RpcFrame
{
	Message(RpcMessage),
	StreamOpen
	{
		id: u64,
	},
	StreamData
	{
		id:   u64,
		data: Bytes,
	},
	StreamEnd
	{
		id: u64,
	},
	/// `from_sender` identifies which side of a unidirectional stream sent the reset.
	/// It disambiguates simultaneous locally/remote-opened streams with the same ID.
	StreamReset
	{
		id:          u64,
		from_sender: bool,
	},
	/// Credit is measured in *frames*, each at most max_stream_data_bytes long.
	StreamWindow
	{
		id:     u64,
		frames: u32,
	},
}

fn object(fields: HashMap<Key, Value>) -> Value { Value::Object(Values::from(fields)) }

#[cfg(feature = "introspect")]
fn take(object: &mut Values, key: &str) -> Option<Value> { object.0.remove(&Key::from(key)) }

#[cfg(not(feature = "introspect"))]
fn take(object: &mut Values, key: &str) -> Option<Value> { object.remove(&Key::from(key)) }

/// Convert the existing RPC envelope to a Minted value.
pub fn message_into_value(message: RpcMessage) -> Value
{
	let mut fields: HashMap<Key, Value> = HashMap::new();
	match message
	{
		RpcMessage::Request { id, method, params } =>
		{
			fields.insert("type".into(), "request".into());
			fields.insert("id".into(), Value::Uint(id));
			fields.insert("method".into(), Value::String(method));
			fields.insert("params".into(), params);
		}
		RpcMessage::Response { id, result } =>
		{
			fields.insert("type".into(), "response".into());
			fields.insert("id".into(), Value::Uint(id));
			match result
			{
				Ok(value) =>
				{
					fields.insert("result".into(), value);
				}
				Err(error) =>
				{
					fields.insert("error".into(), error.into_value());
				}
			}
		}
		RpcMessage::Notification { method, params } =>
		{
			fields.insert("type".into(), "notification".into());
			fields.insert("method".into(), Value::String(method));
			fields.insert("params".into(), params);
		}
	}
	object(fields)
}

fn required_id(fields: &mut Values) -> Result<u64, RpcProtocolError>
{
	match take(fields, "id")
	{
		Some(Value::Uint(id)) => Ok(id),
		_ => Err(RpcProtocolError::InvalidMessage("expected unsigned request ID")),
	}
}

fn required_method(fields: &mut Values) -> Result<String, RpcProtocolError>
{
	match take(fields, "method")
	{
		Some(Value::String(name)) if !name.is_empty() => Ok(name),
		_ => Err(RpcProtocolError::InvalidMessage("expected non-empty method name")),
	}
}

/// Decode the existing RPC envelope. Unknown keys are ignored.
pub fn message_from_value(value: Value) -> Result<RpcMessage, RpcProtocolError>
{
	let Value::Object(mut fields) = value
	else
	{
		return Err(RpcProtocolError::InvalidMessage("RPC envelope must be an object"));
	};
	match take(&mut fields, "type")
	{
		Some(Value::String(kind)) if kind == "request" => Ok(RpcMessage::Request {
			id:     required_id(&mut fields)?,
			method: required_method(&mut fields)?,
			params: take(&mut fields, "params").ok_or(RpcProtocolError::InvalidMessage("request missing params"))?,
		}),
		Some(Value::String(kind)) if kind == "notification" => Ok(RpcMessage::Notification {
			method: required_method(&mut fields)?,
			params: take(&mut fields, "params")
				.ok_or(RpcProtocolError::InvalidMessage("notification missing params"))?,
		}),
		Some(Value::String(kind)) if kind == "response" =>
		{
			let id = required_id(&mut fields)?;
			let result = match (take(&mut fields, "result"), take(&mut fields, "error"))
			{
				(Some(value), None) => Ok(value),
				(None, Some(error)) => Err(RpcError::try_from(&error)?),
				_ =>
				{
					return Err(RpcProtocolError::InvalidMessage(
						"response must have exactly one of result or error",
					));
				}
			};
			Ok(RpcMessage::Response { id, result })
		}
		_ => Err(RpcProtocolError::InvalidMessage("unknown RPC message type")),
	}
}

fn protocol_error(reason: &'static str) -> RpcCallError { RpcProtocolError::InvalidMessage(reason).into() }

fn read_id(payload: &[u8]) -> Result<u64, RpcCallError>
{
	if payload.len() < 8
	{
		return Err(protocol_error("stream frame missing ID"));
	}
	Ok(u64::from_be_bytes(payload[..8].try_into().expect("length checked")))
}

/// Clean EOF at frame boundary returns None. Truncated frames are errors.
/// The bound is checked *before* allocating the frame buffer.
pub async fn read_frame<R: AsyncRead + Unpin>(
	reader: &mut R,
	max_frame_bytes: usize,
	max_stream_data_bytes: usize,
) -> Result<Option<RpcFrame>, RpcCallError>
{
	let mut length_bytes = [0u8; 4];
	match reader.read_exact(&mut length_bytes[..1]).await
	{
		Ok(_) =>
		{}
		Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
		Err(e) => return Err(e.into()),
	}
	reader.read_exact(&mut length_bytes[1..]).await?;
	let length = u32::from_be_bytes(length_bytes) as usize;
	if length > max_frame_bytes
	{
		return Err(RpcProtocolError::FrameTooLarge {
			size: length,
			max:  max_frame_bytes,
		}
		.into());
	}
	if length < 2
	{
		return Err(protocol_error("frame header too short"));
	}

	// Read once; Bytes::slice() makes the stream payload zero-copy thereafter.
	let mut data = vec![0u8; length];
	reader.read_exact(&mut data).await?;
	let bytes = Bytes::from(data);
	if bytes[0] != PROTOCOL_VERSION
	{
		return Err(RpcProtocolError::UnsupportedVersion {
			received: bytes[0],
			expected: PROTOCOL_VERSION,
		}
		.into());
	}
	let payload = bytes.slice(2..);
	let frame = match bytes[1]
	{
		MESSAGE =>
		{
			let value = Value::from_bytes(&payload)
				.map_err(|e| RpcProtocolError::Decode(format!("failed to decode RPC frame: {e}")))?;
			RpcFrame::Message(message_from_value(value)?)
		}
		STREAM_OPEN if payload.len() == 8 => RpcFrame::StreamOpen { id: read_id(&payload)? },
		STREAM_END if payload.len() == 8 => RpcFrame::StreamEnd { id: read_id(&payload)? },
		STREAM_DATA if payload.len() >= 8 =>
		{
			let data = payload.slice(8..);
			if data.is_empty() || data.len() > max_stream_data_bytes
			{
				return Err(protocol_error("invalid stream data size"));
			}
			RpcFrame::StreamData {
				id: read_id(&payload)?,
				data,
			}
		}
		STREAM_RESET if payload.len() == 9 && payload[8] <= 1 => RpcFrame::StreamReset {
			id:          read_id(&payload)?,
			from_sender: payload[8] == 1,
		},
		STREAM_WINDOW if payload.len() == 12 => RpcFrame::StreamWindow {
			id:     read_id(&payload)?,
			frames: u32::from_be_bytes(payload[8..12].try_into().expect("length checked")),
		},
		_ => return Err(protocol_error("invalid or unknown frame type/length")),
	};
	Ok(Some(frame))
}

/// Write one frame. The caller owns the transport writer task.
/// Stream payload bytes are written directly without Minted serialization.
pub async fn write_frame<W: AsyncWrite + Unpin>(
	writer: &mut W,
	frame: RpcFrame,
	max_frame_bytes: usize,
	max_stream_data_bytes: usize,
) -> Result<(), RpcCallError>
{
	let (kind, payload): (u8, Bytes) = match frame
	{
		RpcFrame::Message(message) =>
		{
			let value = message_into_value(message);
			let bytes = value
				.to_bytes()
				.map_err(|e| RpcProtocolError::Encode(format!("failed to encode RPC frame: {e}")))?;
			(MESSAGE, Bytes::from(bytes))
		}
		RpcFrame::StreamOpen { id } => (STREAM_OPEN, Bytes::copy_from_slice(&id.to_be_bytes())),
		RpcFrame::StreamEnd { id } => (STREAM_END, Bytes::copy_from_slice(&id.to_be_bytes())),
		RpcFrame::StreamData { id, data } =>
		{
			if data.is_empty() || data.len() > max_stream_data_bytes
			{
				return Err(protocol_error("invalid stream data size"));
			}
			let length = data
				.len()
				.checked_add(10)
				.ok_or_else(|| protocol_error("frame length overflow"))?;
			if length > max_frame_bytes || length > u32::MAX as usize
			{
				return Err(RpcProtocolError::FrameTooLarge {
					size: length,
					max:  max_frame_bytes.min(u32::MAX as usize),
				}
				.into());
			}
			writer.write_all(&(length as u32).to_be_bytes()).await?;
			writer.write_all(&[PROTOCOL_VERSION, STREAM_DATA]).await?;
			writer.write_all(&id.to_be_bytes()).await?;
			writer.write_all(&data).await?;
			return Ok(());
		}
		RpcFrame::StreamReset { id, from_sender } =>
		{
			let mut payload = [0u8; 9];
			payload[..8].copy_from_slice(&id.to_be_bytes());
			payload[8] = u8::from(from_sender);
			(STREAM_RESET, Bytes::copy_from_slice(&payload))
		}
		RpcFrame::StreamWindow { id, frames } =>
		{
			let mut payload = [0u8; 12];
			payload[..8].copy_from_slice(&id.to_be_bytes());
			payload[8..].copy_from_slice(&frames.to_be_bytes());
			(STREAM_WINDOW, Bytes::copy_from_slice(&payload))
		}
	};
	let length = payload
		.len()
		.checked_add(2)
		.ok_or_else(|| protocol_error("frame length overflow"))?;
	if length > max_frame_bytes || length > u32::MAX as usize
	{
		return Err(RpcProtocolError::FrameTooLarge {
			size: length,
			max:  max_frame_bytes.min(u32::MAX as usize),
		}
		.into());
	}
	writer.write_all(&(length as u32).to_be_bytes()).await?;
	writer.write_all(&[PROTOCOL_VERSION, kind]).await?;
	writer.write_all(&payload).await?;
	Ok(())
}

#[cfg(test)]
mod tests
{
	use super::*;
	#[test]
	fn envelopes_round_trip()
	{
		let cases = [
			RpcMessage::Request {
				id:     7,
				method: "math.add".into(),
				params: Value::Null,
			},
			RpcMessage::Response {
				id:     7,
				result: Ok(Value::Uint(42)),
			},
			RpcMessage::Response {
				id:     7,
				result: Err(RpcError::internal()),
			},
			RpcMessage::Notification {
				method: "ping".into(),
				params: Value::Bool(true),
			},
		];
		for message in cases
		{
			assert_eq!(
				message_from_value(message_into_value(message.clone())).unwrap(),
				message
			);
		}
	}
	#[tokio::test]
	async fn data_round_trip()
	{
		let (mut a, mut b) = tokio::io::duplex(1024);
		let expected = Bytes::from_static(b"hello stream");
		write_frame(
			&mut a,
			RpcFrame::StreamData {
				id:   5,
				data: expected.clone(),
			},
			1024,
			64,
		)
		.await
		.unwrap();
		let frame = read_frame(&mut b, 1024, 64).await.unwrap().unwrap();
		match frame
		{
			RpcFrame::StreamData { id, data } =>
			{
				assert_eq!(id, 5);
				assert_eq!(data, expected);
			}
			_ => panic!("incorrect frame"),
		}
	}
}
