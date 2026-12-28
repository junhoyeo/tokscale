use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{self, Event as Input, KeyEvent, KeyEventKind, MouseEvent, MouseEventKind};

pub enum Event {
    Key(KeyEvent),
    /// A mouse event and when it arrived. A slow frame can delay handling, and
    /// that delay must not count toward the double-click interval.
    Mouse(MouseEvent, Instant),
    Resize(u16, u16),
    FocusGained,
}

pub struct EventHandler {
    rx: mpsc::Receiver<io::Result<Event>>,
    stop: Arc<AtomicBool>,
    tick_rate: Duration,
    next_tick: Instant,
}

fn input_event(event: Input) -> Option<Event> {
    match event {
        Input::Key(key) if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
            Some(Event::Key(key))
        }
        // Mouse capture reports every movement, but no view handles hover.
        Input::Mouse(mouse) if mouse.kind != MouseEventKind::Moved => {
            Some(Event::Mouse(mouse, Instant::now()))
        }
        Input::Resize(w, h) => Some(Event::Resize(w, h)),
        Input::FocusGained => Some(Event::FocusGained),
        _ => None,
    }
}

fn poll_input(timeout: Duration) -> io::Result<Option<Event>> {
    if event::poll(timeout)? {
        Ok(input_event(event::read()?))
    } else {
        Ok(None)
    }
}

impl EventHandler {
    pub fn new_with_pending_keys(tick_rate: Duration, pending_keys: Vec<KeyEvent>) -> Self {
        // Absorb short bursts without letting a blocked terminal accumulate
        // unbounded input. Backpressure, rather than dropping keys or clicks.
        let (tx, rx) = mpsc::sync_channel(32);
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        thread::spawn(move || {
            // The probe can have more keys than fit in the channel. Send them
            // from the reader, in order, before reading any live input.
            for key in pending_keys {
                if tx.send(Ok(Event::Key(key))).is_err() {
                    return;
                }
            }
            while !stopped.load(Ordering::Relaxed) {
                let event = match poll_input(tick_rate) {
                    Ok(None) => continue,
                    Ok(Some(event)) => event,
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(err) => {
                        let _ = tx.send(Err(err));
                        break;
                    }
                };
                if tx.send(Ok(event)).is_err() {
                    break;
                }
            }
        });

        Self {
            rx,
            stop,
            tick_rate,
            next_tick: Instant::now() + tick_rate,
        }
    }

    /// Ticks are a deadline, not queued work. A slow frame can miss any
    /// number of ticks; run just one and still take ready input in that frame.
    pub fn next(&mut self) -> Result<(Option<Event>, bool)> {
        self.next_with_clock(Instant::now)
    }

    fn next_with_clock(&mut self, now: impl Fn() -> Instant) -> Result<(Option<Event>, bool)> {
        let wait = self.next_tick.saturating_duration_since(now());
        let input = match self.rx.recv_timeout(wait) {
            Ok(event) => Some(event?),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(err) => return Err(err.into()),
        };
        let now = now();
        let tick = now >= self.next_tick;
        if tick {
            self.next_tick = now + self.tick_rate;
        }
        Ok((input, tick))
    }
}

impl Drop for EventHandler {
    fn drop(&mut self) {
        // Idle polls no longer send anything to detect a dropped receiver.
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyModifiers, MouseButton};

    #[test]
    fn pending_probe_keys_are_delivered_before_live_input() {
        let expected = KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE);
        let mut handler =
            EventHandler::new_with_pending_keys(Duration::from_secs(5), vec![expected; 64]);
        for _ in 0..64 {
            assert!(matches!(handler.next().unwrap().0, Some(Event::Key(key)) if key == expected));
        }
    }

    #[test]
    fn overdue_tick_and_refresh_are_delivered_together_without_catch_up() {
        let refresh = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE);
        let quit = KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE);
        let (tx, rx) = mpsc::sync_channel(2);
        tx.send(Ok(Event::Key(refresh))).unwrap();
        tx.send(Ok(Event::Key(quit))).unwrap();
        let mut handler = EventHandler {
            rx,
            stop: Arc::default(),
            tick_rate: Duration::from_millis(100),
            next_tick: Instant::now(),
        };
        let resumed = handler.next_tick + Duration::from_secs(2 * 60 * 60);
        let first = handler.next_with_clock(|| resumed).unwrap();
        let second = handler.next_with_clock(|| resumed).unwrap();
        assert!(matches!(first, (Some(Event::Key(key)), true) if key == refresh));
        assert!(matches!(second, (Some(Event::Key(key)), false) if key == quit));

        let idle = handler
            .next_with_clock(|| resumed + Duration::from_millis(100))
            .unwrap();
        assert!(matches!(idle, (None, true)));
    }

    #[test]
    fn ignores_idle_noise_but_forwards_clicks_and_drags() {
        let mouse = |kind| {
            Input::Mouse(MouseEvent {
                kind,
                column: 1,
                row: 2,
                modifiers: KeyModifiers::NONE,
            })
        };
        assert!(input_event(mouse(MouseEventKind::Moved)).is_none());
        assert!(input_event(Input::FocusLost).is_none());
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Drag(MouseButton::Left),
            MouseEventKind::ScrollUp,
        ] {
            assert!(matches!(input_event(mouse(kind)), Some(Event::Mouse(m, _)) if m.kind == kind));
        }
    }

    #[test]
    fn forwards_press_and_repeat_but_not_release() {
        let key = |kind| {
            Input::Key(KeyEvent::new_with_kind(
                KeyCode::Tab,
                KeyModifiers::NONE,
                kind,
            ))
        };
        assert!(input_event(key(KeyEventKind::Press)).is_some());
        assert!(input_event(key(KeyEventKind::Repeat)).is_some());
        assert!(input_event(key(KeyEventKind::Release)).is_none());
    }
}
