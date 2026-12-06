//! A bounded wake bridge keeps GUI locks off capture/receive/decode threads.
use crate::session::FrameNotifier;
use eframe::egui;
use std::{
    io,
    sync::{mpsc, Arc},
    thread,
};

pub(crate) fn frame_notifier(context: egui::Context) -> Result<FrameNotifier, io::Error> {
    coalesced(move || context.request_repaint())
}

fn coalesced(callback: impl Fn() + Send + 'static) -> Result<FrameNotifier, io::Error> {
    // One pending wake is sufficient: the UI always consumes the latest picture.
    // request_repaint takes egui's context lock and may wait during a transition.
    // Only this worker may wait; network admission and VideoToolbox callbacks
    // must never inherit the GUI lock or wait for this bounded channel's space.
    let (sender, receiver) = mpsc::sync_channel(1);
    thread::Builder::new()
        .name("echobind-repaint".into())
        .spawn(move || {
            while receiver.recv().is_ok() {
                callback();
            }
        })?;
    Ok(Arc::new(move || {
        let _ = sender.try_send(());
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };

    #[test]
    fn blocked_gui_wake_coalesces_without_blocking_producer() {
        let calls = Arc::new(AtomicUsize::new(0));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (finished_tx, finished_rx) = mpsc::channel();
        let observed = calls.clone();
        let notifier = coalesced(move || {
            let count = observed.fetch_add(1, Ordering::AcqRel) + 1;
            if count == 1 {
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            }
            finished_tx.send(count).unwrap();
        })
        .unwrap();
        notifier();
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let (producer_tx, producer_rx) = mpsc::channel();
        let producer = {
            let notifier = notifier.clone();
            thread::spawn(move || {
                for _ in 0..10000 {
                    notifier();
                }
                producer_tx.send(()).unwrap();
            })
        };
        let produced = producer_rx.recv_timeout(Duration::from_secs(2));
        // Release before assertions so a failure cannot strand the worker.
        release_tx.send(()).unwrap();
        producer.join().unwrap();
        assert!(
            produced.is_ok(),
            "producer waited for a blocked GUI handler"
        );
        assert_eq!(finished_rx.recv_timeout(Duration::from_secs(2)).unwrap(), 1);
        assert_eq!(finished_rx.recv_timeout(Duration::from_secs(2)).unwrap(), 2);
        assert_eq!(
            calls.load(Ordering::Acquire),
            2,
            "one pending token must coalesce the burst"
        );
    }

    #[test]
    fn idle_worker_exits_when_last_notifier_is_dropped() {
        struct Retired(mpsc::Sender<()>);
        impl Drop for Retired {
            fn drop(&mut self) {
                let _ = self.0.send(());
            }
        }
        let (retired_tx, retired_rx) = mpsc::channel();
        let retired = Retired(retired_tx);
        let notifier = coalesced(move || {
            let _ = &retired;
            panic!("idle worker must not poll its callback");
        })
        .unwrap();
        let clone = notifier.clone();
        drop(notifier);
        assert!(retired_rx.try_recv().is_err());
        drop(clone);
        retired_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    }
}
