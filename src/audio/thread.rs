//! Windows: every call into cpal and the audio endpoints runs on one audio thread (#231).
//!
//! On the UI thread, a COM call that has to wait (cpal's `ActivateAudioInterfaceAsync` for the
//! system output, say) pumps window messages while it waits. A message that arrives then (the
//! display coming back on wake) runs GPUI's window procedure in the middle of xReveal's own update,
//! and GPUI panics: "RefCell already borrowed". So the sound's device calls run on a thread of their
//! own, and the UI waits on a plain channel, which never pumps messages.
//!
//! On macOS nothing changes: [`call`] runs its function where it is.

/// Runs `f` on the audio thread and waits for its result. On macOS, runs it here.
pub fn call<R: Send + 'static>(f: impl FnOnce() -> R + Send + 'static) -> R {
    #[cfg(target_os = "windows")]
    {
        windows::call(f)
    }
    #[cfg(not(target_os = "windows"))]
    {
        f()
    }
}

/// Drops `value` on the audio thread without waiting: the streams are closed where they were
/// opened, and before the next [`call`] runs (the thread takes its jobs in order).
pub fn drop_later<T: Send + 'static>(value: T) {
    #[cfg(target_os = "windows")]
    windows::send(Box::new(move || drop(value)));
    #[cfg(not(target_os = "windows"))]
    drop(value);
}

#[cfg(target_os = "windows")]
mod windows {
    use std::cell::Cell;
    use std::sync::mpsc::{Sender, channel, sync_channel};
    use std::sync::{Mutex, OnceLock};

    type Job = Box<dyn FnOnce() + Send>;

    static JOBS: OnceLock<Mutex<Sender<Job>>> = OnceLock::new();

    thread_local! {
        /// True on the audio thread itself, so a call from inside a job runs at once.
        static ON_AUDIO_THREAD: Cell<bool> = const { Cell::new(false) };
    }

    /// The audio thread, started on first use. A job that panics doesn't take the thread with it.
    fn jobs() -> &'static Mutex<Sender<Job>> {
        JOBS.get_or_init(|| {
            let (sender, receiver) = channel::<Job>();
            std::thread::Builder::new()
                .name("xreveal-audio".into())
                .spawn(move || {
                    ON_AUDIO_THREAD.with(|on| on.set(true));
                    for job in receiver {
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                    }
                })
                .expect("the audio thread starts");
            Mutex::new(sender)
        })
    }

    pub fn send(job: Job) {
        if ON_AUDIO_THREAD.with(Cell::get) {
            return job();
        }
        let sender = jobs().lock().unwrap_or_else(|e| e.into_inner()).clone();
        let _ = sender.send(job);
    }

    pub fn call<R: Send + 'static>(f: impl FnOnce() -> R + Send + 'static) -> R {
        if ON_AUDIO_THREAD.with(Cell::get) {
            return f();
        }
        let (reply, result) = sync_channel(1);
        send(Box::new(move || {
            let _ = reply.send(f());
        }));
        // The job panicked (its panic is already in the log and last-panic.txt): carry it here,
        // where it would have happened before.
        result.recv().unwrap_or_else(|_| panic!("a sound call on the audio thread panicked"))
    }
}

#[cfg(test)]
mod tests {
    use super::{call, drop_later};

    #[test]
    fn a_call_returns_its_result() {
        assert_eq!(call(|| 40 + 2), 42);
        assert_eq!(call(|| call(|| "nested")), "nested");
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn calls_run_on_the_audio_thread_in_order() {
        let here = std::thread::current().id();
        let there = call(|| std::thread::current().id());
        assert_ne!(here, there);
        assert_eq!(call(|| std::thread::current().name().map(str::to_owned)).as_deref(), Some("xreveal-audio"));

        // A drop sent first is done before a later call runs.
        let (sender, receiver) = std::sync::mpsc::channel();
        struct Tell(std::sync::mpsc::Sender<&'static str>);
        impl Drop for Tell {
            fn drop(&mut self) {
                let _ = self.0.send("dropped");
            }
        }
        drop_later(Tell(sender.clone()));
        call(move || sender.send("called").unwrap());
        assert_eq!(receiver.iter().take(2).collect::<Vec<_>>(), ["dropped", "called"]);
    }
}
