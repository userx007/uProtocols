use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress};
use std::io::{Error, ErrorKind};

// WebSocket frame constants
const FIN: u8 = 0x80;
const RSV1: u8 = 0x40; // Compression bit
const OPCODE_TEXT: u8 = 0x01;

/// RFC 7692 section 7.2.1: every message ends with this empty stored block
/// (produced by a sync flush); it is stripped before sending and re-added
/// before inflating.
const DEFLATE_TAIL: [u8; 4] = [0x00, 0x00, 0xFF, 0xFF];

/// Upper bound for a decompressed message (protects against decompression bombs)
const MAX_DECOMPRESSED_SIZE: usize = 16 * 1024 * 1024;

/// Represents the permessage-deflate extension configuration
#[derive(Debug, Clone)]
pub struct DeflateConfig {
    pub server_no_context_takeover: bool,
    pub client_no_context_takeover: bool,
    pub server_max_window_bits: u8,
    pub client_max_window_bits: u8,
}

impl Default for DeflateConfig {
    fn default() -> Self {
        Self {
            server_no_context_takeover: false,
            client_no_context_takeover: false,
            server_max_window_bits: 15,
            client_max_window_bits: 15,
        }
    }
}

/// WebSocket compression handler (server side of a connection).
///
/// One instance per connection: `compress` handles server->client messages
/// (governed by `server_no_context_takeover`) and `decompress` handles
/// client->server messages (governed by `client_no_context_takeover`).
/// Unless context takeover is disabled, the LZ77 window is kept between
/// messages, exactly as RFC 7692 requires.
///
/// Note: the default flate2 backend always uses a 32 KiB window, so the
/// `*_max_window_bits` settings only take part in the negotiation here.
pub struct PermessageDeflate {
    config: DeflateConfig,
    compressor: Compress,
    decompressor: Decompress,
}

impl PermessageDeflate {
    pub fn new(config: DeflateConfig) -> Self {
        Self {
            config,
            // `false` = raw DEFLATE (no zlib header), as the RFC requires
            compressor: Compress::new(Compression::default(), false),
            decompressor: Decompress::new(false),
        }
    }

    /// Compress a message payload
    pub fn compress(&mut self, data: &[u8]) -> Result<Vec<u8>, Error> {
        if self.config.server_no_context_takeover {
            self.compressor.reset();
        }

        let mut out = Vec::with_capacity(data.len() / 2 + 64);
        let mut input = data;

        loop {
            let before = self.compressor.total_in();
            self.compressor
                .compress_vec(input, &mut out, FlushCompress::Sync)
                .map_err(|e| Error::new(ErrorKind::InvalidData, e))?;
            input = &input[(self.compressor.total_in() - before) as usize..];

            // Done when all input was consumed and the sync flush fit in `out`
            if input.is_empty() && out.len() < out.capacity() {
                break;
            }
            out.reserve(out.capacity().max(256));
        }

        // Sync flush always ends with 00 00 FF FF - remove it (RFC 7692 7.2.1)
        if out.ends_with(&DEFLATE_TAIL) {
            out.truncate(out.len() - DEFLATE_TAIL.len());
        }
        Ok(out)
    }

    /// Decompress a message payload
    pub fn decompress(&mut self, data: &[u8]) -> Result<Vec<u8>, Error> {
        if self.config.client_no_context_takeover {
            self.decompressor.reset(false);
        }

        // Add back the trailing bytes removed by the sender
        let mut input = Vec::with_capacity(data.len() + DEFLATE_TAIL.len());
        input.extend_from_slice(data);
        input.extend_from_slice(&DEFLATE_TAIL);

        let mut out = Vec::with_capacity(data.len() * 4 + 64);
        let mut pos = 0;

        loop {
            let before = self.decompressor.total_in();
            self.decompressor
                .decompress_vec(&input[pos..], &mut out, FlushDecompress::Sync)
                .map_err(|e| Error::new(ErrorKind::InvalidData, e))?;
            pos += (self.decompressor.total_in() - before) as usize;

            if out.len() > MAX_DECOMPRESSED_SIZE {
                return Err(Error::new(ErrorKind::InvalidData, "decompressed message too large"));
            }
            // Done when all input was consumed and the output did not fill up
            if pos >= input.len() && out.len() < out.capacity() {
                break;
            }
            out.reserve(out.capacity().max(1024));
        }
        Ok(out)
    }

    /// Create a WebSocket frame with compressed payload
    pub fn create_compressed_frame(&mut self, message: &str) -> Result<Vec<u8>, std::io::Error> {
        let payload = message.as_bytes();
        let compressed = self.compress(payload)?;
        
        let mut frame = Vec::new();
        
        // First byte: FIN | RSV1 | OPCODE
        frame.push(FIN | RSV1 | OPCODE_TEXT);
        
        // Payload length encoding
        let len = compressed.len();
        if len < 126 {
            frame.push(len as u8);
        } else if len <= 0xFFFF {
            frame.push(126);
            frame.push((len >> 8) as u8);
            frame.push((len & 0xFF) as u8);
        } else {
            frame.push(127);
            for i in (0..8).rev() {
                frame.push((len >> (i * 8)) as u8);
            }
        }
        
        // Compressed payload
        frame.extend_from_slice(&compressed);
        
        Ok(frame)
    }

    /// Parse a compressed WebSocket frame
    pub fn parse_compressed_frame(&mut self, frame: &[u8]) -> Result<String, Box<dyn std::error::Error>> {
        if frame.is_empty() {
            return Err("Empty frame".into());
        }
        
        let first_byte = frame[0];
        let is_compressed = (first_byte & RSV1) != 0;
        
        if !is_compressed {
            return Err("Frame is not compressed".into());
        }
        
        // Extract payload length
        let (payload_start, _payload_len) = if frame.len() < 2 {
            return Err("Invalid frame".into());
        } else {
            let len_byte = frame[1] & 0x7F;
            if len_byte < 126 {
                (2, len_byte as usize)
            } else if len_byte == 126 && frame.len() >= 4 {
                let len = ((frame[2] as usize) << 8) | (frame[3] as usize);
                (4, len)
            } else if len_byte == 127 && frame.len() >= 10 {
                let mut len = 0usize;
                for i in 0..8 {
                    len = (len << 8) | (frame[2 + i] as usize);
                }
                (10, len)
            } else {
                return Err("Invalid length encoding".into());
            }
        };
        
        // Extract and decompress payload
        let compressed_payload = &frame[payload_start..];
        let decompressed = self.decompress(compressed_payload)?;
        
        Ok(String::from_utf8(decompressed)?)
    }

    /// Generate handshake offer header value
    pub fn build_handshake_offer(&self) -> String {
        let mut params = vec!["permessage-deflate".to_string()];
        
        if self.config.server_no_context_takeover {
            params.push("server_no_context_takeover".to_string());
        }
        
        if self.config.client_no_context_takeover {
            params.push("client_no_context_takeover".to_string());
        }
        
        if self.config.client_max_window_bits != 15 {
            params.push(format!("client_max_window_bits={}", self.config.client_max_window_bits));
        }
        
        params.join("; ")
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config = DeflateConfig::default();
    let mut compressor = PermessageDeflate::new(config);
    
    // Test message
    let message = "Hello, WebSocket! This is a test message that will be \
                   compressed using permessage-deflate. Repeated text: \
                   test test test test test test test test test";
    
    println!("Original message size: {} bytes", message.len());
    println!("Original: {}\n", message);
    
    // Compress
    let compressed = compressor.compress(message.as_bytes())?;
    println!("Compressed size: {} bytes", compressed.len());
    println!("Compression ratio: {:.2}%", 
             (compressed.len() as f64 / message.len() as f64) * 100.0);
    println!("Savings: {:.2}%\n", 
             (1.0 - compressed.len() as f64 / message.len() as f64) * 100.0);
    
    // Decompress
    let decompressed = compressor.decompress(&compressed)?;
    let result = String::from_utf8(decompressed)?;
    
    println!("Decompressed: {}", result);
    println!("Match: {}\n", if message == result { "YES" } else { "NO" });
    
    // Create full WebSocket frame
    let frame = compressor.create_compressed_frame(message)?;
    println!("Full WebSocket frame size: {} bytes", frame.len());
    println!("Frame header (first byte): 0x{:02X}", frame[0]);
    println!("RSV1 bit set: {}", if (frame[0] & RSV1) != 0 { "YES" } else { "NO" });
    println!("FIN bit set: {}", if (frame[0] & FIN) != 0 { "YES" } else { "NO" });
    
    // Test frame parsing
    let parsed_message = compressor.parse_compressed_frame(&frame)?;
    println!("\nParsed message from frame: {}", parsed_message);
    println!("Parse match: {}", if message == parsed_message { "YES" } else { "NO" });
    
    // Display handshake offer
    println!("\nHandshake offer:");
    println!("Sec-WebSocket-Extensions: {}", compressor.build_handshake_offer());
    
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_compression_decompression() {
        let config = DeflateConfig::default();
        let mut compressor = PermessageDeflate::new(config);
        
        let original = "Test message with some repeated content: test test test";
        let compressed = compressor.compress(original.as_bytes()).unwrap();
        let decompressed = compressor.decompress(&compressed).unwrap();
        
        assert_eq!(original.as_bytes(), decompressed.as_slice());
        assert!(compressed.len() < original.len());
    }

    #[test]
    fn test_frame_creation_parsing() {
        let config = DeflateConfig::default();
        let mut compressor = PermessageDeflate::new(config);
        
        let message = "Hello, WebSocket compression!";
        let frame = compressor.create_compressed_frame(message).unwrap();
        let parsed = compressor.parse_compressed_frame(&frame).unwrap();
        
        assert_eq!(message, parsed);
        assert!(frame[0] & RSV1 != 0); // Check RSV1 bit is set
    }

    #[test]
    fn test_context_takeover_across_messages() {
        let mut sender = PermessageDeflate::new(DeflateConfig::default());
        let mut receiver = PermessageDeflate::new(DeflateConfig::default());

        let msg = "{\"type\":\"update\",\"payload\":\"hello hello hello hello\"}";
        let first = sender.compress(msg.as_bytes()).unwrap();
        let second = sender.compress(msg.as_bytes()).unwrap();

        // The 2nd copy back-references the 1st through the shared window
        assert!(second.len() < first.len());
        assert_eq!(receiver.decompress(&first).unwrap(), msg.as_bytes());
        assert_eq!(receiver.decompress(&second).unwrap(), msg.as_bytes());
    }

    #[test]
    fn test_no_context_takeover() {
        let config = DeflateConfig {
            server_no_context_takeover: true,
            client_no_context_takeover: true,
            ..DeflateConfig::default()
        };
        let mut sender = PermessageDeflate::new(config.clone());
        let mut receiver = PermessageDeflate::new(config);

        let msg = b"independent message independent message";
        let a = sender.compress(msg).unwrap();
        let b = sender.compress(msg).unwrap();
        assert_eq!(a, b); // every message is self-contained
        assert_eq!(receiver.decompress(&b).unwrap(), msg);
    }

    #[test]
    fn test_large_and_empty_messages() {
        let mut pmd = PermessageDeflate::new(DeflateConfig::default());
        let big: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let packed = pmd.compress(&big).unwrap();
        assert_eq!(pmd.decompress(&packed).unwrap(), big);

        let empty = pmd.compress(b"").unwrap();
        assert_eq!(pmd.decompress(&empty).unwrap(), b"");
    }

    #[test]
    fn test_decompression_bomb_is_rejected() {
        let mut pmd = PermessageDeflate::new(DeflateConfig::default());
        let bomb = vec![0u8; MAX_DECOMPRESSED_SIZE + 1024];
        let packed = pmd.compress(&bomb).unwrap();
        assert!(packed.len() < 100 * 1024); // tiny on the wire...
        assert!(pmd.decompress(&packed).is_err()); // ...but refused when inflating
    }
}