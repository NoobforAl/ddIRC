//! Implementation of IRC codec for Tokio.
use bytes::BytesMut;
use tokio_util::codec::{Decoder, Encoder};

use crate::error;
use crate::line::LineCodec;
use crate::command::Command;
use crate::message::Message;
use crate::response::Response;

/// An IRC codec built around an inner codec.
pub struct IrcCodec {
    inner: LineCodec,
}

impl IrcCodec {
    /// Creates a new instance of IrcCodec wrapping a LineCodec with the specific encoding.
    pub fn new(label: &str) -> error::Result<IrcCodec> {
        LineCodec::new(label).map(|codec| IrcCodec { inner: codec })
    }

    /// Sanitizes the input string by cutting up to (and including) the first occurence of a line
    /// terminiating phrase (`\r\n`, `\r`, or `\n`). This is used in sending messages through the
    /// codec to prevent the injection of additional commands.
    pub fn sanitize(mut data: String) -> String {
        // n.b. ordering matters here to prefer "\r\n" over "\r"
        if let Some((pos, len)) = ["\r\n", "\r", "\n"]
            .iter()
            .flat_map(|needle| data.find(needle).map(|pos| (pos, needle.len())))
            .min_by_key(|&(pos, _)| pos)
        {
            data.truncate(pos + len);
        }
        data
    }
}

/// Hand over "that nick is taken" and "that nick is not allowed" as numerics the
/// `irc` crate does not recognise.
///
/// It answers both by itself, whatever they were about: with the next of its
/// alternative nicks, or, when it has none left, by ending the connection. So
/// asking for a nick somebody has renamed you to something you did not ask for,
/// or disconnected you. Whoever uses the crate sees them either way.
fn leave_nicks_to_the_caller(mut message: Message) -> Message {
    if let Command::Response(
        response @ (Response::ERR_NICKNAMEINUSE | Response::ERR_ERRONEOUSNICKNAME),
        args,
    ) = message.command
    {
        message.command = Command::Raw((response as u16).to_string(), args);
    }
    message
}

impl Decoder for IrcCodec {
    type Item = Message;
    type Error = error::ProtocolError;

    fn decode(&mut self, src: &mut BytesMut) -> error::Result<Option<Message>> {
        // A line that is not a message is passed over. An error here ends the
        // connection, which is out of proportion to one malformed line.
        while let Some(line) = self.inner.decode(src)? {
            if let Ok(message) = line.parse::<Message>() {
                return Ok(Some(leave_nicks_to_the_caller(message)));
            }
        }
        Ok(None)
    }
}

impl Encoder<Message> for IrcCodec {
    type Error = error::ProtocolError;

    fn encode(&mut self, msg: Message, dst: &mut BytesMut) -> error::Result<()> {
        self.inner.encode(IrcCodec::sanitize(msg.to_string()), dst)
    }
}
