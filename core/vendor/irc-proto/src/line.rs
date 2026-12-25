//! Implementation of line-delimiting codec for Tokio.

use std::io;

use bytes::BytesMut;
#[cfg(feature = "encoding")]
use encoding::label::encoding_from_whatwg_label;
#[cfg(feature = "encoding")]
use encoding::{DecoderTrap, EncoderTrap, EncodingRef};
use tokio_util::codec::{Decoder, Encoder};

use crate::error;

/// The longest line this will hold, line ending included, in bytes.
///
/// ddIRC's one change to this crate. Upstream buffers until it sees a newline,
/// so a server that never sends one grows the buffer until the process is killed,
/// taking every other connection in the app with it. Nothing above this codec can
/// stop that, because it all runs once a line has been decoded.
///
/// IRC allows 512 bytes plus 8191 of message tags, so this is roughly twice the
/// largest legal line, and the same bound the local server holds its clients to.
pub const MAX_LINE_BYTES: usize = 16 * 1024;

fn too_long() -> error::ProtocolError {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("the server sent a line longer than {MAX_LINE_BYTES} bytes"),
    )
    .into()
}

/// A line-based codec parameterized by an encoding.
pub struct LineCodec {
    #[cfg(feature = "encoding")]
    encoding: EncodingRef,
    next_index: usize,
}

impl LineCodec {
    /// Creates a new instance of LineCodec from the specified encoding.
    pub fn new(label: &str) -> error::Result<LineCodec> {
        // Only read when the `encoding` feature is on, and ddIRC builds this
        // crate without it, so every build printed an unused-variable warning
        // for a parameter whose signature has to stay as it is: the `irc` crate
        // calls it. Taken here, behind the same cfg, rather than allowed.
        #[cfg(not(feature = "encoding"))]
        let _ = label;

        Ok(LineCodec {
            #[cfg(feature = "encoding")]
            encoding: match encoding_from_whatwg_label(label) {
                Some(x) => x,
                None => {
                    return Err(error::ProtocolError::Io(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        &format!("Attempted to use unknown codec {}.", label)[..],
                    )));
                }
            },
            next_index: 0,
        })
    }
}

impl Decoder for LineCodec {
    type Item = String;
    type Error = error::ProtocolError;

    fn decode(&mut self, src: &mut BytesMut) -> error::Result<Option<String>> {
        if let Some(offset) = src[self.next_index..].iter().position(|b| *b == b'\n') {
            if self.next_index + offset + 1 > MAX_LINE_BYTES {
                return Err(too_long());
            }

            // Remove the next frame from the buffer.
            let line = src.split_to(self.next_index + offset + 1);

            // Set the search start index back to 0 since we found a newline.
            self.next_index = 0;

            #[cfg(feature = "encoding")]
            {
                // Decode the line using the codec's encoding.
                match self.encoding.decode(line.as_ref(), DecoderTrap::Replace) {
                    Ok(data) => Ok(Some(data)),
                    Err(data) => Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        &format!("Failed to decode {} as {}.", data, self.encoding.name())[..],
                    )
                    .into()),
                }
            }

            #[cfg(not(feature = "encoding"))]
            {
                // Replaced, not refused, as the `encoding` branch above does.
                // Bytes in another encoding are ordinary on IRC, and an error
                // here ends the connection: one message in Latin-1 from anybody
                // in any channel disconnected everyone using this client.
                Ok(Some(String::from_utf8_lossy(&line).into_owned()))
            }
        } else {
            // Everything buffered is one unfinished line, since none of it has a
            // line ending, so its length is the length of that line.
            if src.len() > MAX_LINE_BYTES {
                return Err(too_long());
            }

            // Set the search start index to the current length since we know that none of the
            // characters we've already looked at are newlines.
            self.next_index = src.len();
            Ok(None)
        }
    }
}

impl Encoder<String> for LineCodec {
    type Error = error::ProtocolError;

    fn encode(&mut self, msg: String, dst: &mut BytesMut) -> error::Result<()> {
        #[cfg(feature = "encoding")]
        {
            // Encode the message using the codec's encoding.
            let data: error::Result<Vec<u8>> = self
                .encoding
                .encode(&msg, EncoderTrap::Replace)
                .map_err(|data| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        &format!("Failed to encode {} as {}.", data, self.encoding.name())[..],
                    )
                    .into()
                });
            // Write the encoded message to the output buffer.
            dst.extend(&data?);
        }

        #[cfg(not(feature = "encoding"))]
        {
            dst.extend(msg.into_bytes());
        }

        Ok(())
    }
}
