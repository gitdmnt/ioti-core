//! OWNER: TaskCore. The concurrency slots of sub-agent tasks (`max_concurrent_tasks`), resizable while they
//! are held, and the slot of one turn, which a usage limit wait gives back until the window resets.

use std::sync::{Arc, Mutex};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

/// A semaphore whose size can change while permits are out. Growing adds permits; shrinking forgets the
/// free ones and takes the rest back as they are released (the debt), before any waiter gets them.
pub struct Slots {
    sem: Arc<Semaphore>,
    size: Mutex<Size>,
}

#[derive(Default)]
struct Size {
    max: usize,
    /// Permits still to forget on release (a shrink below the permits in use).
    debt: usize,
}

/// One held slot; dropping it gives the slot back (or pays the debt of a shrink).
pub struct Permit {
    inner: Option<OwnedSemaphorePermit>,
    slots: Arc<Slots>,
}

impl Drop for Permit {
    fn drop(&mut self) {
        let Some(p) = self.inner.take() else { return };
        let mut size = self.slots.size.lock().unwrap();
        if size.debt > 0 {
            size.debt -= 1;
            p.forget();
        }
    }
}

impl Slots {
    pub fn new(max: usize) -> Arc<Self> {
        let max = max.max(1);
        Arc::new(Self {
            sem: Arc::new(Semaphore::new(max)),
            size: Mutex::new(Size { max, debt: 0 }),
        })
    }

    pub fn max(&self) -> usize {
        self.size.lock().unwrap().max
    }

    /// Free slots right now.
    pub fn available(&self) -> usize {
        self.sem.available_permits()
    }

    /// Changes the size (at least 1). Turns already running keep their slots; a shrink only stops new ones.
    pub fn resize(&self, max: usize) {
        let max = max.max(1);
        let mut size = self.size.lock().unwrap();
        if max > size.max {
            let grow = max - size.max;
            let paid = grow.min(size.debt);
            size.debt -= paid;
            self.sem.add_permits(grow - paid);
        } else {
            let shrink = size.max - max;
            let forgot = self.sem.forget_permits(shrink);
            size.debt += shrink - forgot;
        }
        size.max = max;
    }

    /// Waits for a slot. None when `cancel` fires first.
    pub async fn acquire(self: &Arc<Self>, cancel: &CancellationToken) -> Option<Permit> {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            p = self.sem.clone().acquire_owned() => Some(Permit {
                inner: Some(p.expect("slots semaphore is never closed")),
                slots: self.clone(),
            }),
        }
    }
}

/// The slot of one turn (`agent::LoopParams::slot`). The agent loop gives it back while a usage limit wait
/// sleeps and takes it again before the request is sent again, so a wait of hours or days never holds a slot.
pub struct TurnSlot {
    slots: Arc<Slots>,
    held: Mutex<Option<Permit>>,
    /// Called with true when taking the slot again has to wait (all slots in use), and with false once that
    /// wait got the slot, e.g. to show the task as queued meanwhile.
    on_queue: Box<dyn Fn(bool) + Send + Sync>,
}

impl TurnSlot {
    pub fn new(
        slots: Arc<Slots>,
        held: Option<Permit>,
        on_queue: Box<dyn Fn(bool) + Send + Sync>,
    ) -> Self {
        Self {
            slots,
            held: Mutex::new(held),
            on_queue,
        }
    }

    pub fn is_held(&self) -> bool {
        self.held.lock().unwrap().is_some()
    }

    /// Gives the slot back (nothing when not held).
    pub fn release(&self) {
        drop(self.held.lock().unwrap().take());
    }

    /// Takes a slot unless one is held. False when `cancel` fires first.
    pub async fn take(&self, cancel: &CancellationToken) -> bool {
        if self.is_held() {
            return true;
        }
        let queued = self.slots.available() == 0;
        if queued {
            (self.on_queue)(true);
        }
        let Some(p) = self.slots.acquire(cancel).await else {
            return false;
        };
        *self.held.lock().unwrap() = Some(p);
        if queued {
            (self.on_queue)(false);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn grow_and_shrink_while_held() {
        let slots = Slots::new(2);
        let none = CancellationToken::new();
        let a = slots.acquire(&none).await.unwrap();
        let b = slots.acquire(&none).await.unwrap();
        assert_eq!(slots.available(), 0);

        slots.resize(3);
        assert_eq!(slots.available(), 1);
        let c = slots.acquire(&none).await.unwrap();

        // Three held, shrunk to one: the first two releases are forgotten.
        slots.resize(1);
        assert_eq!(slots.max(), 1);
        drop(a);
        assert_eq!(slots.available(), 0);
        drop(b);
        assert_eq!(slots.available(), 0);
        drop(c);
        assert_eq!(slots.available(), 1);

        slots.resize(0); // clamped to 1
        assert_eq!(slots.max(), 1);
        assert_eq!(slots.available(), 1);
    }

    #[tokio::test]
    async fn shrink_then_grow_before_release() {
        let slots = Slots::new(2);
        let none = CancellationToken::new();
        let a = slots.acquire(&none).await.unwrap();
        let b = slots.acquire(&none).await.unwrap();
        slots.resize(1); // debt 1
        slots.resize(3); // pays the debt, adds 1
        assert_eq!(slots.available(), 1);
        drop(a);
        drop(b);
        assert_eq!(slots.available(), 3);
    }

    #[tokio::test]
    async fn acquire_cancelled_while_full() {
        let slots = Slots::new(1);
        let none = CancellationToken::new();
        let _a = slots.acquire(&none).await.unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        assert!(slots.acquire(&cancel).await.is_none());
        assert_eq!(slots.available(), 0);
    }

    #[tokio::test]
    async fn turn_slot_release_and_take() {
        let slots = Slots::new(1);
        let none = CancellationToken::new();
        let queued = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let q = queued.clone();
        let p = slots.acquire(&none).await;
        let turn = TurnSlot::new(
            slots.clone(),
            p,
            Box::new(move |queued| {
                if queued {
                    q.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
            }),
        );
        turn.release();
        assert_eq!(slots.available(), 1);
        let other = slots.acquire(&none).await.unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        assert!(!turn.take(&cancel).await);
        assert_eq!(queued.load(std::sync::atomic::Ordering::SeqCst), 1);
        drop(other);
        assert!(turn.take(&none).await);
        assert_eq!(slots.available(), 0);
        drop(turn);
        assert_eq!(slots.available(), 1);
    }
}
