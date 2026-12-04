use std::sync::{Arc, mpsc};

pub type Id = usize;

#[derive(Default)]
pub struct Channel<T: Clone> {
    channels: Vec<(Id, mpsc::Sender<T>)>,
}

pub struct Consumer<T: Clone> {
    id: Id,
    receiver: mpsc::Receiver<T>,
}

#[derive(Clone)]
pub struct Producer<T: Clone> {
    channel: Arc<Channel<T>>,
}

impl<T: Clone> Channel<T> {
    pub fn new_consumer(&mut self) -> Consumer<T> {
        let id = self.channels.len() + 1;
        let (sender, receiver) = mpsc::channel();
        self.channels.push((id, sender));

        Consumer { id, receiver }
    }

    pub fn new_producer(self: Arc<Self>) -> Producer<T> {
        Producer { channel: self }
    }

    fn send_data(self: Arc<Self>, data: T, id: Option<Id>) {
        self.channels
            .iter()
            .filter(|(item_id, _sender)| *item_id != id.unwrap_or(0))
            .for_each(|(_id, sender)| {
                let _ = sender.send(data.clone());
            });
    }
}

impl<T: Clone> Consumer<T> {
    #[allow(unused)]
    pub fn id(&self) -> Id {
        self.id
    }

    #[allow(unused)]
    pub fn recv(&self) -> Result<T, mpsc::RecvError> {
        self.receiver.recv()
    }

    pub fn try_recv(&self) -> Result<T, mpsc::TryRecvError> {
        self.receiver.try_recv()
    }

    /// Drops every message waiting, and returns how many there were.
    pub fn discard(&self) -> usize {
        self.receiver.try_iter().count()
    }
}

impl<T: Clone> Producer<T> {
    pub fn produce(&self, data: T) {
        self.channel.clone().send_data(data, None)
    }

    #[allow(unused)]
    pub fn produce_without_loopback(&self, data: T, id: Id) {
        self.channel.clone().send_data(data, Some(id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discard_drops_only_this_consumers_queue() {
        let mut channel = Channel::default();
        let dropped = channel.new_consumer();
        let kept = channel.new_consumer();
        let producer = Arc::new(channel).new_producer();

        producer.produce(1);
        producer.produce(2);

        assert_eq!(dropped.discard(), 2);
        assert_eq!(dropped.discard(), 0);
        assert_eq!(dropped.try_recv(), Err(mpsc::TryRecvError::Empty));
        assert_eq!(kept.try_recv(), Ok(1));
        assert_eq!(kept.try_recv(), Ok(2));
    }
}
