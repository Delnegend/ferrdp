// SPDX-License-Identifier: LGPL-2.1-only OR LGPL-3.0-only OR LicenseRef-KDE-Accepted-LGPL

//! Shared `PipeWire` mainloop worker thread lifecycle and S16LE audio format pod helpers.

use std::sync::Once;
use std::thread::{self, JoinHandle};

use libspa::param::audio::{AudioFormat as SpaAudioFormat, AudioInfoRaw};
use pipewire as pw;

/// Ensures `pipewire::init()` is invoked at most once per process across video and audio workers.
static PW_INIT: Once = Once::new();

/// Dedicated `PipeWire` mainloop thread with synchronous startup handshake and clean drop stop.
pub struct PipeWireThread {
    /// Channel signaling the `PipeWire` mainloop to quit.
    stop_tx: pw::channel::Sender<()>,
    /// Join handle for the worker thread, taken on [`Self::stop`].
    thread: Option<JoinHandle<()>>,
}

impl PipeWireThread {
    /// Spawns a named `PipeWire` worker thread, creates its `MainLoopRc` and `ContextRc`,
    /// attaches the stop channel, and invokes `setup_and_run`.
    ///
    /// `setup_and_run` configures its `PipeWire` stream/listeners and calls `run_loop()` once
    /// ready (which signals startup success to the caller and blocks inside `mainloop.run()`).
    pub fn spawn(
        thread_name: impl Into<String>,
        label: &'static str,
        setup_and_run: impl FnOnce(
            &pw::main_loop::MainLoopRc,
            &pw::context::ContextRc,
            &mut dyn FnMut(),
        ) -> Result<(), String>
        + Send
        + 'static,
    ) -> Result<Self, String> {
        PW_INIT.call_once(pw::init);
        let (stop_tx, stop_rx) = pw::channel::channel::<()>();
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);

        let thread = thread::Builder::new()
            .name(thread_name.into())
            .spawn(move || {
                let result = (|| -> Result<(), String> {
                    let mainloop = pw::main_loop::MainLoopRc::new(None)
                        .map_err(|e| format!("creating PipeWire {label} MainLoop: {e}"))?;
                    let context = pw::context::ContextRc::new(&mainloop, None)
                        .map_err(|e| format!("creating PipeWire {label} Context: {e}"))?;

                    let mainloop_weak = mainloop.downgrade();
                    let _stop_attached = stop_rx.attach(mainloop.loop_(), move |()| {
                        if let Some(ml) = mainloop_weak.upgrade() {
                            ml.quit();
                        }
                    });

                    let mut ran = false;
                    let mut run_loop = || {
                        ran = true;
                        let _ = ready_tx.send(Ok(()));
                        mainloop.run();
                    };
                    setup_and_run(&mainloop, &context, &mut run_loop)?;
                    if !ran {
                        let _ = ready_tx.send(Ok(()));
                    }
                    Ok(())
                })();
                if let Err(err) = result {
                    let _ = ready_tx.send(Err(err));
                }
            })
            .map_err(|e| format!("spawning PipeWire {label} thread: {e}"))?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                stop_tx,
                thread: Some(thread),
            }),
            Ok(Err(err)) => {
                let _ = thread.join();
                Err(err)
            }
            Err(_) => {
                let _ = thread.join();
                Err(format!("PipeWire {label} thread exited before ready"))
            }
        }
    }

    /// Creates a no-op completed thread handle for unit tests that exercise ownership logic.
    #[cfg(test)]
    pub fn mock() -> Self {
        let (stop_tx, _stop_rx) = pw::channel::channel::<()>();
        let thread = thread::spawn(|| {});
        Self {
            stop_tx,
            thread: Some(thread),
        }
    }

    /// Signals the `PipeWire` mainloop to quit and joins the worker thread.
    pub fn stop(&mut self) {
        let _ = self.stop_tx.send(());
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for PipeWireThread {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Serializes an S16LE `PipeWire` `EnumFormat` audio pod for `sample_rate` Hz and `channels`.
pub fn build_s16le_format_pod(
    sample_rate: u32,
    channels: u16,
    label: &str,
) -> Result<Vec<u8>, String> {
    let mut audio_info = AudioInfoRaw::new();
    audio_info.set_format(SpaAudioFormat::S16LE);
    audio_info.set_rate(sample_rate);
    audio_info.set_channels(u32::from(channels));

    let obj = libspa::pod::Object {
        type_: libspa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: libspa::param::ParamType::EnumFormat.as_raw(),
        properties: audio_info.into(),
    };

    libspa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &libspa::pod::Value::Object(obj),
    )
    .map(|(cursor, _)| cursor.into_inner())
    .map_err(|e| format!("serializing PipeWire {label} format pod: {e:?}"))
}
