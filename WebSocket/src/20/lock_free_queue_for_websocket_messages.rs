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
