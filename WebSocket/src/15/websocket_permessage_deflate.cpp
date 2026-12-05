#include <algorithm>
#include <cstdint>
#include <cstring>
#include <iostream>
#include <stdexcept>
#include <vector>
#include <zlib.h>

// WebSocket frame header bits
#define WS_FIN 0x80
#define WS_RSV1 0x40  // Compression bit
#define WS_OPCODE_TEXT 0x01

class PermessageDeflate {
private:
    z_stream deflate_stream{};
    z_stream inflate_stream{};
    int window_bits;
    bool no_context_takeover;   // reset the LZ77 window after every message
    static constexpr size_t kMaxMessageSize = 16 * 1024 * 1024;  // decompression-bomb guard

public:
    PermessageDeflate(int window_bits = 15,
                      bool no_context_takeover = false)
        : window_bits(window_bits),
          no_context_takeover(no_context_takeover) {

        // Initialize deflate stream (compression); negative window bits = raw DEFLATE
        if (deflateInit2(&deflate_stream, Z_DEFAULT_COMPRESSION,
                        Z_DEFLATED, -window_bits, 8,
                        Z_DEFAULT_STRATEGY) != Z_OK) {
            throw std::runtime_error("Failed to initialize deflate");
        }

        // Initialize inflate stream (decompression)
        if (inflateInit2(&inflate_stream, -window_bits) != Z_OK) {
            deflateEnd(&deflate_stream);
            throw std::runtime_error("Failed to initialize inflate");
        }
    }

    ~PermessageDeflate() {
        deflateEnd(&deflate_stream);
        inflateEnd(&inflate_stream);
    }

    PermessageDeflate(const PermessageDeflate&) = delete;
    PermessageDeflate& operator=(const PermessageDeflate&) = delete;

    // Compress a message payload
    std::vector<uint8_t> compress(const std::vector<uint8_t>& data) {
        if (no_context_takeover) {
            deflateReset(&deflate_stream);
        }

        std::vector<uint8_t> out;
        deflate_stream.next_in = const_cast<uint8_t*>(data.data());
        deflate_stream.avail_in = static_cast<uInt>(data.size());

        // Keep calling deflate() with more room until the sync flush is complete
        do {
            const size_t old_size = out.size();
            const size_t chunk = std::max<size_t>(256, data.size() / 2);
            out.resize(old_size + chunk);
            deflate_stream.next_out = out.data() + old_size;
            deflate_stream.avail_out = static_cast<uInt>(chunk);

            int ret = deflate(&deflate_stream, Z_SYNC_FLUSH);
            if (ret != Z_OK && ret != Z_BUF_ERROR) {
                throw std::runtime_error("Compression failed");
            }
            out.resize(old_size + chunk - deflate_stream.avail_out);
        } while (deflate_stream.avail_out == 0);

        // Remove the trailing 00 00 FF FF added by Z_SYNC_FLUSH (RFC 7692 7.2.1)
        if (out.size() >= 4 &&
            out[out.size() - 4] == 0x00 && out[out.size() - 3] == 0x00 &&
            out[out.size() - 2] == 0xFF && out[out.size() - 1] == 0xFF) {
            out.resize(out.size() - 4);
        }
        return out;
    }

    // Decompress a message payload
    std::vector<uint8_t> decompress(const std::vector<uint8_t>& data) {
        if (no_context_takeover) {
            inflateReset(&inflate_stream);
        }

        // Add back the trailing bytes removed by the sender
        std::vector<uint8_t> input = data;
        input.insert(input.end(), {0x00, 0x00, 0xFF, 0xFF});

        std::vector<uint8_t> out;
        inflate_stream.next_in = input.data();
        inflate_stream.avail_in = static_cast<uInt>(input.size());

        // Loop until all input is consumed and the last call did not fill the buffer
        do {
            const size_t old_size = out.size();
            const size_t chunk = std::max<size_t>(1024, data.size() * 4);
            out.resize(old_size + chunk);
            inflate_stream.next_out = out.data() + old_size;
            inflate_stream.avail_out = static_cast<uInt>(chunk);

            int ret = inflate(&inflate_stream, Z_SYNC_FLUSH);
            if (ret != Z_OK && ret != Z_BUF_ERROR && ret != Z_STREAM_END) {
                throw std::runtime_error("Decompression failed");
            }
            out.resize(old_size + chunk - inflate_stream.avail_out);

            if (out.size() > kMaxMessageSize) {
                throw std::runtime_error("Decompressed message too large");
            }
            if (ret == Z_STREAM_END) break;
        } while (inflate_stream.avail_in > 0 || inflate_stream.avail_out == 0);

        return out;
    }

    // Create WebSocket frame with compression
    std::vector<uint8_t> createCompressedFrame(const std::string& message) {
        std::vector<uint8_t> payload(message.begin(), message.end());
        std::vector<uint8_t> compressed = compress(payload);
        
        std::vector<uint8_t> frame;
        
        // First byte: FIN, RSV1 (compression), opcode
        frame.push_back(WS_FIN | WS_RSV1 | WS_OPCODE_TEXT);
        
        // Payload length
        size_t len = compressed.size();
        if (len < 126) {
            frame.push_back(static_cast<uint8_t>(len));
        } else if (len <= 0xFFFF) {
            frame.push_back(126);
            frame.push_back((len >> 8) & 0xFF);
            frame.push_back(len & 0xFF);
        } else {
            frame.push_back(127);
            for (int i = 7; i >= 0; --i) {
                frame.push_back((len >> (i * 8)) & 0xFF);
            }
        }
        
        // Payload data
        frame.insert(frame.end(), compressed.begin(), compressed.end());
        
        return frame;
    }
    
    // Parse handshake extension header
    static std::string buildHandshakeOffer() {
        return "permessage-deflate; client_max_window_bits";
    }
};

// Example usage
int main() {
    try {
        PermessageDeflate compressor(15, false);
        
        // Original message
        std::string message = "Hello, WebSocket! This is a test message that "
                            "will be compressed using permessage-deflate. "
                            "Repeated text: test test test test test";
        
        std::cout << "Original message size: " << message.size() 
                  << " bytes\n";
        std::cout << "Original: " << message << "\n\n";
        
        // Compress
        std::vector<uint8_t> payload(message.begin(), message.end());
        std::vector<uint8_t> compressed = compressor.compress(payload);
        
        std::cout << "Compressed size: " << compressed.size() << " bytes\n";
        std::cout << "Compression ratio: " 
                  << (100.0 * compressed.size() / message.size()) 
                  << "%\n\n";
        
        // Decompress
        std::vector<uint8_t> decompressed = compressor.decompress(compressed);
        std::string result(decompressed.begin(), decompressed.end());
        
        std::cout << "Decompressed: " << result << "\n";
        std::cout << "Match: " << (message == result ? "YES" : "NO") << "\n\n";
        
        // Create full WebSocket frame
        std::vector<uint8_t> frame = compressor.createCompressedFrame(message);
        std::cout << "Full WebSocket frame size: " << frame.size() 
                  << " bytes\n";
        std::cout << "Frame header (first byte): 0x" << std::hex 
                  << static_cast<int>(frame[0]) << std::dec << "\n";
        std::cout << "RSV1 bit set: " 
                  << ((frame[0] & WS_RSV1) ? "YES" : "NO") << "\n";
        
    } catch (const std::exception& e) {
        std::cerr << "Error: " << e.what() << "\n";
        return 1;
    }
    
    return 0;
}