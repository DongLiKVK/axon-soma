pub struct RingBuffer<T> {
    buf: Vec<Option<T>>,
    head: usize,
    len: usize,
}

impl<T> RingBuffer<T> {
    pub fn new(cap: usize) -> Self {
        let mut buf = Vec::with_capacity(cap);
        for _ in 0..cap { buf.push(None); }
        Self { buf, head: 0, len: 0 }
    }

    pub fn len(&self) -> usize { self.len }
    pub fn is_empty(&self) -> bool { self.len == 0 }

    pub fn push(&mut self, value: T) {
        if self.buf.is_empty() { return; }
        let idx = self.len % self.buf.len();
        self.buf[idx] = Some(value);
        if self.len < self.buf.len() { self.len += 1; }
    }

    pub fn get(&self, idx: usize) -> Option<&T> {
        if idx >= self.len { return None; }
        self.buf[idx].as_ref()
    }

    pub fn pop(&mut self) -> Option<T> {
        if self.len == 0 { return None; }
        self.len -= 1;
        self.buf[self.head].take()
    }
}
