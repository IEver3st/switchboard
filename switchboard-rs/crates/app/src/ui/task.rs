use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};

use anyhow::{Result, anyhow, bail};

struct Shared {
    cancel: AtomicBool,
    stage: Mutex<(String, Option<f32>)>,
}

pub struct Job {
    shared: Arc<Shared>,
    ctx: egui::Context,
}

impl Job {
    pub fn cancel(&self) -> &AtomicBool {
        &self.shared.cancel
    }

    pub fn check(&self) -> Result<()> {
        if self.shared.cancel.load(Ordering::Relaxed) {
            bail!("cancelled");
        }
        Ok(())
    }

    pub fn stage(&self, text: impl Into<String>, fraction: Option<f32>) {
        let next = (text.into(), fraction.map(|f| (f.clamp(0.0, 1.0) * 200.0).round() / 200.0));
        let mut stage = self.shared.stage.lock().unwrap_or_else(|e| e.into_inner());
        if *stage != next {
            *stage = next;
            self.ctx.request_repaint();
        }
    }
}

pub struct Task<T> {
    shared: Arc<Shared>,
    rx: mpsc::Receiver<Result<T>>,
}

impl<T: Send + 'static> Task<T> {
    pub fn start(ctx: &egui::Context, name: &str, work: impl FnOnce(&Job) -> Result<T> + Send + 'static) -> Task<T> {
        let shared = Arc::new(Shared { cancel: AtomicBool::new(false), stage: Mutex::new((String::new(), None)) });
        let (tx, rx) = mpsc::channel();
        let job = Job { shared: shared.clone(), ctx: ctx.clone() };
        let _ = std::thread::Builder::new().name(name.into()).spawn(move || {
            let result = work(&job);
            let _ = tx.send(result);
            job.ctx.request_repaint();
        });
        Task { shared, rx }
    }

    pub fn poll(&self) -> Option<Result<T>> {
        match self.rx.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(Err(anyhow!("it stopped unexpectedly"))),
        }
    }

    pub fn stage(&self) -> (String, Option<f32>) {
        self.shared.stage.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl<T> Drop for Task<T> {
    fn drop(&mut self) {
        self.shared.cancel.store(true, Ordering::Relaxed);
    }
}
