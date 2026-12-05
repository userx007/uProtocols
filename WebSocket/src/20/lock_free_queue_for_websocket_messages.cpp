// Lock-free message queues for WebSocket servers (C++17)
//
//   * MpscQueue  - multiple producers, single consumer (Vyukov intrusive MPSC)
//   * SpscRing   - single producer, single consumer ring buffer
//
// Build:  g++ -std=c++17 -O2 -pthread -Wall -Wextra lock_free_queue_for_websocket_messages.cpp -o lockfree_queue

#include <atomic>
#include <cstddef>
#include <cstdio>
#include <string>
#include <thread>
#include <utility>
#include <vector>

// WebSocket message handed from I/O threads to a worker
struct WsMessage {
    std::string data;
    int connection_id = 0;
};

// ============ MPSC QUEUE (Vyukov) ============
//
// Producers publish with ONE atomic exchange on `head_` and then link the
// previous node to the new one. The consumer only touches `tail_`, which is
// private to it. A producer's last access to a node is the store to its
// `next` pointer, and the consumer frees a node only after it has seen a
// non-null `next` - so plain `delete` is safe (no ABA, no use-after-free).
//
// Note: between a producer's exchange and its `next` store the queue can look
// empty to the consumer even though an element is "in flight". That is
// harmless - the consumer simply retries on its next poll.
class MpscQueue {
public:
    MpscQueue() {
        Node* stub = new Node();
        head_.store(stub, std::memory_order_relaxed);
        tail_ = stub;
    }

    ~MpscQueue() {
        WsMessage tmp;
        while (try_dequeue(tmp)) {}
        delete tail_;  // the remaining stub node
    }

    MpscQueue(const MpscQueue&) = delete;
    MpscQueue& operator=(const MpscQueue&) = delete;

    // Thread-safe for any number of producers (wait-free).
    void enqueue(WsMessage msg) {
        Node* node = new Node();
        node->msg = std::move(msg);
        count_.fetch_add(1, std::memory_order_relaxed);
        Node* prev = head_.exchange(node, std::memory_order_acq_rel);
        prev->next.store(node, std::memory_order_release);
    }

    // Single consumer thread only.
    bool try_dequeue(WsMessage& out) {
        Node* next = tail_->next.load(std::memory_order_acquire);
        if (next == nullptr) {
            return false;  // empty (or a producer is mid-publish)
        }
        out = std::move(next->msg);
        delete tail_;      // old stub / consumed node
        tail_ = next;      // `next` becomes the new stub
        count_.fetch_sub(1, std::memory_order_relaxed);
        return true;
    }

    // Approximate size, for monitoring only.
    size_t size_approx() const { return count_.load(std::memory_order_relaxed); }

private:
    struct Node {
        std::atomic<Node*> next{nullptr};
        WsMessage msg;
    };

    std::atomic<Node*> head_;                 // producers: most recently added node
    alignas(64) Node* tail_;                  // consumer only: current stub
    alignas(64) std::atomic<size_t> count_{0};
};

// ============ SPSC RING BUFFER ============
// One producer thread, one consumer thread. One slot is kept free to tell
// "full" from "empty", so usable capacity is `capacity - 1`.
class SpscRing {
public:
    explicit SpscRing(size_t capacity) : buf_(capacity < 2 ? 2 : capacity), cap_(buf_.size()) {}

    // Takes an rvalue reference so the caller's message is only moved from on success.
    bool push(WsMessage&& msg) {
        const size_t w = write_pos_.load(std::memory_order_relaxed);
        const size_t next_w = (w + 1) % cap_;
        if (next_w == read_pos_.load(std::memory_order_acquire)) {
            return false;  // full
        }
        buf_[w] = std::move(msg);
        write_pos_.store(next_w, std::memory_order_release);  // publish to consumer
        return true;
    }

    bool pop(WsMessage& out) {
        const size_t r = read_pos_.load(std::memory_order_relaxed);
        if (r == write_pos_.load(std::memory_order_acquire)) {
            return false;  // empty
        }
        out = std::move(buf_[r]);
        read_pos_.store((r + 1) % cap_, std::memory_order_release);  // free the slot
        return true;
    }

private:
    std::vector<WsMessage> buf_;
    const size_t cap_;
    alignas(64) std::atomic<size_t> write_pos_{0};
    alignas(64) std::atomic<size_t> read_pos_{0};
};

// ============ USAGE EXAMPLE / SELF-TEST ============

int main() {
    constexpr int kProducers = 4;
    constexpr int kPerProducer = 1000;
    constexpr int kExpected = kProducers * kPerProducer;

    // --- MPSC: 4 producers, 1 consumer (this thread) ---
    MpscQueue queue;
    std::vector<std::thread> producers;
    for (int p = 0; p < kProducers; ++p) {
        producers.emplace_back([&queue, p] {
            for (int i = 0; i < kPerProducer; ++i) {
                queue.enqueue({"Message " + std::to_string(i) + " from thread " + std::to_string(p),
                               p * kPerProducer + i});
            }
        });
    }

    int processed = 0;
    int last_seq[kProducers];
    for (int& s : last_seq) s = -1;
    bool order_ok = true;

    WsMessage msg;
    while (processed < kExpected) {
        if (queue.try_dequeue(msg)) {
            const int producer = msg.connection_id / kPerProducer;
            const int seq = msg.connection_id % kPerProducer;
            if (seq != last_seq[producer] + 1) order_ok = false;  // per-producer FIFO
            last_seq[producer] = seq;
            ++processed;
        } else {
            std::this_thread::yield();
        }
    }
    for (auto& t : producers) t.join();
    std::printf("MPSC: processed=%d, per-producer FIFO order %s, leftover=%zu\n",
                processed, order_ok ? "OK" : "VIOLATED", queue.size_approx());

    // --- SPSC: 1 producer thread, 1 consumer (this thread) ---
    SpscRing ring(64);
    std::thread producer([&ring] {
        for (int i = 0; i < kPerProducer; ++i) {
            WsMessage m{"frame " + std::to_string(i), i};
            while (!ring.push(std::move(m))) {
                std::this_thread::yield();  // ring full - retry; m is untouched
            }
        }
    });
    int received = 0;
    bool spsc_ok = true;
    while (received < kPerProducer) {
        if (ring.pop(msg)) {
            if (msg.connection_id != received) spsc_ok = false;
            ++received;
        } else {
            std::this_thread::yield();
        }
    }
    producer.join();
    std::printf("SPSC: received=%d, order %s\n", received, spsc_ok ? "OK" : "VIOLATED");

    return (order_ok && spsc_ok && processed == kExpected) ? 0 : 1;
}
