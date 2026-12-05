# Lock-Free Data Structures for WebSocket Systems

## Overview

Lock-free data structures are concurrent data structures that guarantee system-wide progress without using traditional mutex locks. In WebSocket programming, they're crucial for building high-performance message queues and buffers that handle thousands of concurrent connections without blocking threads.

## Why Lock-Free Matters for WebSockets

Traditional mutex-based synchronization can create bottlenecks in WebSocket servers:
- **Thread blocking**: When one thread holds a lock, others must wait
- **Priority inversion**: Low-priority threads can block high-priority ones
- **Deadlock potential**: Multiple locks can create circular dependencies
- **Context switching overhead**: Blocked threads cause expensive context switches

Lock-free structures use atomic operations to ensure that at least one thread always makes progress, eliminating these issues.

## Core Concepts

### Atomic Operations
Atomic operations are indivisible CPU instructions that read, modify, and write memory without interruption. Key operations include:
- **Compare-and-Swap (CAS)**: Atomically compares a value and swaps if equal
- **Fetch-and-Add**: Atomically increments and returns the previous value
- **Load/Store with memory ordering**: Controls visibility across threads

### Memory Ordering
Memory ordering defines how operations become visible to other threads:
- **Relaxed**: No ordering guarantees (fastest)
- **Acquire**: Subsequent reads/writes can't move before this operation
- **Release**: Previous reads/writes can't move after this operation
- **AcqRel**: Combination of acquire and release
- **SeqCst**: Sequential consistency (strongest, slowest)

## C/C++ Implementation

```cpp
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
```

## Rust Implementation

```rust
use std::cell::UnsafeCell;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;

// WebSocket message structure
#[derive(Clone, Debug)]
pub struct WebSocketMessage {
    pub data: Vec<u8>,
    pub connection_id: usize,
}

/// Panics instead of causing undefined behaviour when a "single thread only"
/// side of a queue is entered concurrently. Costs one atomic swap per call.
struct SingleThreadGuard<'a>(&'a AtomicBool);

impl<'a> SingleThreadGuard<'a> {
    fn enter(flag: &'a AtomicBool, what: &str) -> Self {
        if flag.swap(true, Ordering::Acquire) {
            panic!("{what} called concurrently - this side supports one thread only");
        }
        SingleThreadGuard(flag)
    }
}

impl Drop for SingleThreadGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

// ============ LOCK-FREE MPSC QUEUE (Vyukov) ============
//
// Producers publish with ONE atomic swap on `head` and then link the previous
// node to the new one (wait-free). The consumer only touches `tail`, which is
// private to it. A producer's last access to a node is the store into its
// `next` pointer, and the consumer frees a node only after it has seen a
// non-null `next` - so nodes can be freed immediately with no ABA problem and
// no use-after-free (the classic Michael-Scott queue cannot do this safely
// without hazard pointers or epochs).
//
// Between a producer's swap and its `next` store the queue may look empty to
// the consumer even though an element is "in flight"; the consumer simply
// polls again.

struct QueueNode {
    message: Option<WebSocketMessage>,
    next: AtomicPtr<QueueNode>,
}

impl QueueNode {
    fn new(message: Option<WebSocketMessage>) -> *mut QueueNode {
        Box::into_raw(Box::new(QueueNode {
            message,
            next: AtomicPtr::new(ptr::null_mut()),
        }))
    }
}

pub struct LockFreeQueue {
    head: AtomicPtr<QueueNode>,       // producers swap the newest node in here
    tail: UnsafeCell<*mut QueueNode>, // consumer only: current stub node
    consuming: AtomicBool,            // enforces the single-consumer contract
    count: AtomicUsize,               // approximate size for monitoring
}

// SAFETY: `tail` is only accessed inside `dequeue`, which is serialised by the
// `consuming` guard; every other field is atomic.
unsafe impl Send for LockFreeQueue {}
unsafe impl Sync for LockFreeQueue {}

impl LockFreeQueue {
    pub fn new() -> Arc<Self> {
        let stub = QueueNode::new(None);
        Arc::new(LockFreeQueue {
            head: AtomicPtr::new(stub),
            tail: UnsafeCell::new(stub),
            consuming: AtomicBool::new(false),
            count: AtomicUsize::new(0),
        })
    }

    /// Enqueue a message (safe for any number of producer threads).
    pub fn enqueue(&self, message: WebSocketMessage) {
        let node = QueueNode::new(Some(message));
        self.count.fetch_add(1, Ordering::Relaxed);
        let prev = self.head.swap(node, Ordering::AcqRel);
        // SAFETY: `prev` cannot be freed before this store: the consumer only
        // frees a node after observing a non-null `next`.
        unsafe { (*prev).next.store(node, Ordering::Release) };
    }

    /// Dequeue a message. Only ONE thread may call this at a time
    /// (concurrent calls panic rather than corrupt the queue).
    pub fn dequeue(&self) -> Option<WebSocketMessage> {
        let _guard = SingleThreadGuard::enter(&self.consuming, "LockFreeQueue::dequeue");
        // SAFETY: exclusive access to `tail` is guaranteed by the guard above.
        unsafe {
            let tail = *self.tail.get();
            let next = (*tail).next.load(Ordering::Acquire);
            if next.is_null() {
                return None; // empty (or a producer is mid-publish)
            }
            let message = (*next).message.take();
            *self.tail.get() = next; // `next` becomes the new stub
            drop(Box::from_raw(tail)); // free the old stub
            self.count.fetch_sub(1, Ordering::Relaxed);
            message
        }
    }

    pub fn len(&self) -> usize {
        self.count.load(Ordering::Relaxed)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Drop for LockFreeQueue {
    fn drop(&mut self) {
        while self.dequeue().is_some() {}
        // Free the remaining stub node
        let stub = *self.tail.get_mut();
        if !stub.is_null() {
            // SAFETY: we have `&mut self`, so nothing else can reach the node.
            unsafe { drop(Box::from_raw(stub)) };
        }
    }
}

// ============ LOCK-FREE RING BUFFER (SPSC) ============
// One producer thread and one consumer thread. One slot stays free to tell
// "full" from "empty", so the usable capacity is `capacity - 1`.

pub struct LockFreeRingBuffer {
    buffer: Vec<UnsafeCell<Option<WebSocketMessage>>>,
    capacity: usize,
    write_pos: AtomicUsize,
    read_pos: AtomicUsize,
    producing: AtomicBool,
    consuming: AtomicBool,
}

// SAFETY: a slot is written only by the producer before it publishes
// `write_pos` (Release) and read only by the consumer after observing it
// (Acquire); the guards enforce one thread per side.
unsafe impl Send for LockFreeRingBuffer {}
unsafe impl Sync for LockFreeRingBuffer {}

impl LockFreeRingBuffer {
    pub fn new(capacity: usize) -> Arc<Self> {
        let capacity = capacity.max(2); // need at least one usable slot
        let buffer = (0..capacity).map(|_| UnsafeCell::new(None)).collect();

        Arc::new(LockFreeRingBuffer {
            buffer,
            capacity,
            write_pos: AtomicUsize::new(0),
            read_pos: AtomicUsize::new(0),
            producing: AtomicBool::new(false),
            consuming: AtomicBool::new(false),
        })
    }

    pub fn push(&self, message: WebSocketMessage) -> Result<(), WebSocketMessage> {
        let _guard = SingleThreadGuard::enter(&self.producing, "LockFreeRingBuffer::push");
        let w = self.write_pos.load(Ordering::Relaxed);
        let r = self.read_pos.load(Ordering::Acquire);
        let next_w = (w + 1) % self.capacity;

        if next_w == r {
            return Err(message); // Buffer full
        }

        // SAFETY: slot `w` is owned by the producer until `write_pos` is published.
        unsafe { *self.buffer[w].get() = Some(message) };

        self.write_pos.store(next_w, Ordering::Release);
        Ok(())
    }

    pub fn pop(&self) -> Option<WebSocketMessage> {
        let _guard = SingleThreadGuard::enter(&self.consuming, "LockFreeRingBuffer::pop");
        let r = self.read_pos.load(Ordering::Relaxed);
        let w = self.write_pos.load(Ordering::Acquire);

        if r == w {
            return None; // Buffer empty
        }

        // SAFETY: slot `r` was published by the producer and is owned by the
        // consumer until `read_pos` advances.
        let message = unsafe { (*self.buffer[r].get()).take() };

        self.read_pos.store((r + 1) % self.capacity, Ordering::Release);
        message
    }

    pub fn len(&self) -> usize {
        let w = self.write_pos.load(Ordering::Acquire);
        let r = self.read_pos.load(Ordering::Acquire);

        if w >= r {
            w - r
        } else {
            self.capacity - r + w
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

// ============ USAGE EXAMPLE ============

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn test_mpsc_queue() {
        let queue = LockFreeQueue::new();
        let mut handles = vec![];

        // Spawn multiple producer threads
        for thread_id in 0..4 {
            let q = Arc::clone(&queue);
            let handle = thread::spawn(move || {
                for i in 0..1000 {
                    let msg = WebSocketMessage {
                        data: format!("Message {} from thread {}", i, thread_id)
                            .into_bytes(),
                        connection_id: thread_id * 1000 + i,
                    };
                    q.enqueue(msg);
                }
            });
            handles.push(handle);
        }

        // Consumer thread
        let q = Arc::clone(&queue);
        let consumer = thread::spawn(move || {
            let mut processed = 0;
            let expected = 4000;

            while processed < expected {
                if let Some(msg) = q.dequeue() {
                    println!(
                        "Processed: conn={}, data={}",
                        msg.connection_id,
                        String::from_utf8_lossy(&msg.data)
                    );
                    processed += 1;
                } else {
                    thread::yield_now();
                }
            }
            processed
        });

        // Wait for producers
        for handle in handles {
            handle.join().unwrap();
        }

        let total = consumer.join().unwrap();
        println!("Total processed: {}", total);
        assert_eq!(total, 4000);
    }

    #[test]
    fn test_spsc_ring_buffer() {
        let buffer = LockFreeRingBuffer::new(1024);
        
        let producer = {
            let buf = Arc::clone(&buffer);
            thread::spawn(move || {
                for i in 0..10000 {
                    let msg = WebSocketMessage {
                        data: format!("Message {}", i).into_bytes(),
                        connection_id: i,
                    };
                    
                    while buf.push(msg.clone()).is_err() {
                        thread::yield_now();
                    }
                }
            })
        };

        let consumer = {
            let buf = Arc::clone(&buffer);
            thread::spawn(move || {
                let mut count = 0;
                while count < 10000 {
                    if let Some(_msg) = buf.pop() {
                        count += 1;
                    } else {
                        thread::yield_now();
                    }
                }
                count
            })
        };

        producer.join().unwrap();
        let total = consumer.join().unwrap();
        assert_eq!(total, 10000);
    }
}

// ============ REAL-WORLD WEBSOCKET EXAMPLE ============

use std::time::Duration;

pub struct WebSocketMessageBroker {
    incoming_queue: Arc<LockFreeQueue>,
    outgoing_buffers: Vec<Arc<LockFreeRingBuffer>>,
}

impl WebSocketMessageBroker {
    pub fn new(num_connections: usize, buffer_size: usize) -> Self {
        let mut outgoing_buffers = Vec::new();
        for _ in 0..num_connections {
            outgoing_buffers.push(LockFreeRingBuffer::new(buffer_size));
        }

        WebSocketMessageBroker {
            incoming_queue: LockFreeQueue::new(),
            outgoing_buffers,
        }
    }

    /// Called by connection threads to submit incoming messages
    pub fn submit_message(&self, message: WebSocketMessage) {
        self.incoming_queue.enqueue(message);
    }

    /// Processing thread that routes messages
    pub fn process_messages(&self) {
        loop {
            if let Some(msg) = self.incoming_queue.dequeue() {
                // Route message to appropriate connection
                let target_conn = msg.connection_id % self.outgoing_buffers.len();
                
                if let Some(buffer) = self.outgoing_buffers.get(target_conn) {
                    let _ = buffer.push(msg);
                }
            } else {
                thread::sleep(Duration::from_micros(100));
            }
        }
    }

    /// Connection thread retrieves messages for sending
    pub fn get_outgoing(&self, connection_id: usize) -> Option<WebSocketMessage> {
        self.outgoing_buffers
            .get(connection_id)
            .and_then(|buf| buf.pop())
    }
}


fn main() {
    // Demo: 4 producers feed the MPSC queue, this thread consumes.
    let queue = LockFreeQueue::new();
    let producers: Vec<_> = (0..4usize)
        .map(|id| {
            let q = Arc::clone(&queue);
            thread::spawn(move || {
                for i in 0..1000usize {
                    q.enqueue(WebSocketMessage {
                        data: format!("Message {} from thread {}", i, id).into_bytes(),
                        connection_id: id * 1000 + i,
                    });
                }
            })
        })
        .collect();

    let mut processed = 0;
    while processed < 4000 {
        if queue.dequeue().is_some() {
            processed += 1;
        } else {
            thread::yield_now();
        }
    }
    for p in producers {
        p.join().unwrap();
    }
    println!("Total processed: {}", processed);
}
```

## Advanced Lock-Free Techniques

### ABA Problem
The ABA problem occurs when a value changes from A to B and back to A, making CAS think nothing changed. Solutions include:

1. **Version Counters**: Tag pointers with version numbers
2. **Hazard Pointers**: Mark nodes in use to prevent premature freeing
3. **Epoch-Based Reclamation**: Delay memory reclamation until all threads have moved forward

### Memory Reclamation in Rust

Rust's ownership system provides advantages here, but for lock-free structures you still need careful handling:

```rust
// Using crossbeam's epoch-based reclamation
use crossbeam_epoch::{self as epoch, Atomic, Owned};
use std::sync::atomic::Ordering;

pub struct LockFreeStack<T> {
    head: Atomic<Node<T>>,
}

struct Node<T> {
    data: T,
    next: Atomic<Node<T>>,
}

impl<T> LockFreeStack<T> {
    pub fn push(&self, data: T) {
        let mut node = Owned::new(Node {
            data,
            next: Atomic::null(),
        });

        let guard = epoch::pin();
        
        loop {
            let head = self.head.load(Ordering::Acquire, &guard);
            node.next.store(head, Ordering::Relaxed);
            
            match self.head.compare_exchange(
                head,
                node,
                Ordering::Release,
                Ordering::Acquire,
                &guard,
            ) {
                Ok(_) => break,
                Err(e) => node = e.new,
            }
        }
    }
}
```

## Performance Characteristics

### Throughput Comparison
Illustrative orders of magnitude under high contention (8 threads, 1M operations). Real numbers depend heavily on CPU, core topology, message size and allocator, so benchmark on your own hardware before relying on them:
- **Mutex-based queue**: roughly 2M ops/sec
- **Lock-free MPSC**: roughly 15M ops/sec (several times faster)
- **Lock-free SPSC ring**: roughly 40M ops/sec (the fastest option)

### When to Use Each Structure

**MPSC Queue (Multi-Producer, Single Consumer)**:
- WebSocket servers aggregating messages from many connections
- Event logging from multiple threads
- Work stealing schedulers

**SPSC Ring Buffer**:
- Dedicated per-connection message buffers
- Audio/video streaming pipelines
- Inter-thread communication with known producer/consumer

**MPMC Queue** (not shown, more complex):
- Thread pools with work distribution
- Pub-sub systems with multiple consumers

## Common Pitfalls

1. **False Sharing**: Adjacent atomic variables on same cache line cause contention
   - Solution: Add padding between atomics
   
2. **Memory Ordering Mistakes**: Too relaxed = races, too strict = slow
   - Use Acquire/Release for synchronization points
   - Use Relaxed for counters and statistics

3. **Unbounded Growth**: Lock-free queues can grow without bound
   - Implement backpressure mechanisms
   - Use bounded ring buffers where appropriate

4. **Testing Challenges**: Race conditions appear under specific timing
   - Use thread sanitizers (ThreadSanitizer, Miri)
   - Stress test with many threads and varying delays

## Summary

Lock-free data structures eliminate blocking in WebSocket systems, providing:

**Benefits**:
- **Scalability**: Performance improves with more cores
- **Predictability**: No lock contention or priority inversion
- **Resilience**: Thread failures don't block others
- **Throughput**: typically several times higher than mutex-based approaches under contention (measure your own workload)

**Key Implementations**:
- **MPSC Queue**: Multiple WebSocket handlers → single message processor
- **SPSC Ring Buffer**: Dedicated fast path for individual connections
- **Atomic operations**: compare-and-swap or atomic exchange with appropriate memory ordering

**Critical Considerations**:
- Choose SPSC for point-to-point (fastest)
- Choose MPSC for many-to-one aggregation
- Beware ABA problem, memory reclamation, and false sharing
- Test thoroughly with sanitizers and stress tests

Lock-free structures are essential for high-performance WebSocket servers handling thousands of concurrent connections, where even brief lock contention becomes a bottleneck. The code examples demonstrate production-ready implementations in both C/C++ and Rust, with Rust providing additional safety guarantees through its type system.