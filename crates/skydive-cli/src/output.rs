//! Everything the program writes goes through one thread, so a host that reads slowly holds up
//! neither the next request, which may be a `trip`, nor the capture.

use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;

use serde_json::{json, Value};
use skydive_core::capture::FrameEvent;

use crate::capture::frame_json;
use crate::Answer;

pub enum Line {
    Answer {
        id: Value,
        answer: Answer,
    },
    Frame {
        session: u32,
        event: FrameEvent,
        stopped: Arc<AtomicBool>,
        queued: Arc<AtomicUsize>,
    },
    /// Nothing more comes.
    End,
}

#[derive(Clone)]
pub struct Output(Sender<Line>);

impl Output {
    /// The thread ends with [`Line::End`], after everything sent before it.
    pub fn start() -> (Self, JoinHandle<()>) {
        let (send, lines) = channel();
        let writer = std::thread::spawn(move || {
            for line in lines {
                let message = match line {
                    Line::Answer { id, answer } => match answer {
                        Ok(result) => json!({ "id": id, "result": result }),
                        Err(error) => json!({ "id": id, "error": error }),
                    },
                    Line::Frame {
                        session,
                        event,
                        stopped,
                        queued,
                    } => {
                        queued.fetch_sub(1, Ordering::AcqRel);
                        if stopped.load(Ordering::Acquire) {
                            continue;
                        }
                        frame_json(session, &event)
                    }
                    Line::End => break,
                };
                // A host that no longer reads has gone; its closed stdin ends the program.
                let mut out = std::io::stdout().lock();
                let _ = writeln!(out, "{message}").and_then(|()| out.flush());
            }
        });
        (Self(send), writer)
    }

    pub fn send(&self, line: Line) {
        let _ = self.0.send(line);
    }

    pub fn answer(&self, id: Value, answer: Answer) {
        self.send(Line::Answer { id, answer });
    }
}
