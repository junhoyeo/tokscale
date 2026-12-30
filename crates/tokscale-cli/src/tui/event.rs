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
    /// that delay must not count toward the double-click interval. `None` when
    /// the input queue filled and the event waited unread in the terminal
    /// buffer, where its arrival time is no longer known.
    Mouse(MouseEvent, Option<Instant>),
    Resize(u16, u16),
    FocusGained,
}

pub struct EventHandler {
    rx: mpsc::Receiver<io::Result<Event>>,
    stop: Arc<AtomicBool>,
    tick_rate: Duration,
    next_tick: Instant,
}

enum PollResult {
    Timeout,
    Ignored,
    Event(Event),
}

fn input_event(event: Input, reliable_timestamp: bool) -> Option<Event> {
    match event {
        Input::Key(key) if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
            Some(Event::Key(key))
        }
        // Mouse capture reports every movement, but no view handles hover.
        Input::Mouse(mouse) if mouse.kind != MouseEventKind::Moved => {
            Some(Event::Mouse(mouse, reliable_timestamp.then(Instant::now)))
        }
        Input::Resize(w, h) => Some(Event::Resize(w, h)),
        Input::FocusGained => Some(Event::FocusGained),
        _ => None,
    }
}

fn poll_input(timeout: Duration, reliable_timestamp: bool) -> io::Result<PollResult> {
    if !event::poll(timeout)? {
        return Ok(PollResult::Timeout);
    }
    Ok(match input_event(event::read()?, reliable_timestamp) {
        Some(event) => PollResult::Event(event),
        None => PollResult::Ignored,
    })
}

fn send_event(
    tx: &mpsc::SyncSender<io::Result<Event>>,
    event: Event,
    backpressured: &mut bool,
) -> bool {
    match tx.try_send(Ok(event)) {
        Ok(()) => true,
        Err(mpsc::TrySendError::Full(event)) => {
            *backpressured = true;
            tx.send(event).is_ok()
        }
        Err(mpsc::TrySendError::Disconnected(_)) => false,
    }
}

fn run_reader_loop(
    tx: &mpsc::SyncSender<io::Result<Event>>,
    stopped: &AtomicBool,
    tick_rate: Duration,
    pending_keys: Vec<KeyEvent>,
    mut poll: impl FnMut(Duration, bool) -> io::Result<PollResult>,
) {
    let mut backpressured = false;
    // The probe can have more keys than fit in the channel. Send them
    // from the reader, in order, before reading any live input.
    for key in pending_keys {
        if !send_event(tx, Event::Key(key), &mut backpressured) {
            return;
        }
    }
    while !stopped.load(Ordering::Relaxed) {
        let (timeout, reliable_timestamp) = if backpressured {
            (Duration::ZERO, false)
        } else {
            (tick_rate, true)
        };
        let event = match poll(timeout, reliable_timestamp) {
            Ok(PollResult::Timeout) => {
                backpressured = false;
                continue;
            }
            Ok(PollResult::Ignored) => continue,
            Ok(PollResult::Event(event)) => event,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => {
                let _ = tx.send(Err(err));
                break;
            }
        };
        if !send_event(tx, event, &mut backpressured) {
            break;
        }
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
            run_reader_loop(&tx, &stopped, tick_rate, pending_keys, poll_input);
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
        assert!(input_event(mouse(MouseEventKind::Moved), true).is_none());
        assert!(input_event(Input::FocusLost, true).is_none());
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Drag(MouseButton::Left),
            MouseEventKind::ScrollUp,
        ] {
            assert!(matches!(
                input_event(mouse(kind), true),
                Some(Event::Mouse(m, Some(_))) if m.kind == kind
            ));
            assert!(matches!(
                input_event(mouse(kind), false),
                Some(Event::Mouse(m, None)) if m.kind == kind
            ));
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
        assert!(input_event(key(KeyEventKind::Press), true).is_some());
        assert!(input_event(key(KeyEventKind::Repeat), true).is_some());
        assert!(input_event(key(KeyEventKind::Release), true).is_none());
    }

    #[test]
    fn backpressured_backlog_drops_click_timestamps_until_buffer_drains() {
        use std::collections::VecDeque;

        let click = |row| {
            Input::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 4,
                row,
                modifiers: KeyModifiers::NONE,
            })
        };
        let moved = Input::Mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            column: 4,
            row: 5,
            modifiers: KeyModifiers::NONE,
        });

        let (tx, rx) = mpsc::sync_channel(2);
        let (filled_tx, filled_rx) = mpsc::sync_channel(1);
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);

        // Two events fill the capacity-2 channel, the third blocks the reader
        // on `send`, and everything already queued behind it (including an
        // ignored motion event and two clicks) must be delivered without
        // timestamps until a zero-timeout poll observes an empty input buffer.
        let mut scripted: VecDeque<Option<Input>> = VecDeque::from([
            Some(click(1)), // slot 1 (reliable)
            Some(click(2)), // slot 2 (reliable)
            Some(click(3)), // blocks on full channel (still read before blocking)
            Some(moved),    // ignored event must NOT clear backpressure
            Some(click(4)), // queued while blocked -> None timestamp
            Some(click(5)), // queued while blocked -> None timestamp
            None,           // buffer drained -> clears backpressure
            Some(click(6)), // fresh live click -> Some timestamp
        ]);
        let mut calls = 0usize;

        let handle = thread::spawn(move || {
            run_reader_loop(
                &tx,
                &stopped,
                Duration::from_millis(50),
                Vec::new(),
                |timeout, reliable| {
                    calls += 1;
                    if calls == 3 {
                        // Slots 1 and 2 are already in the channel; signal before
                        // returning the 3rd event so the test waits until `send` blocks.
                        let _ = filled_tx.send(());
                    }
                    if matches!(calls, 4..=7) {
                        assert_eq!(timeout, Duration::ZERO);
                        assert!(!reliable);
                    }
                    match scripted.pop_front() {
                        Some(Some(input)) => Ok(match input_event(input, reliable) {
                            Some(ev) => PollResult::Event(ev),
                            None => PollResult::Ignored,
                        }),
                        Some(None) => Ok(PollResult::Timeout),
                        None => {
                            stopped.store(true, Ordering::Relaxed);
                            Ok(PollResult::Timeout)
                        }
                    }
                },
            );
        });

        filled_rx.recv().unwrap();
        // Give the reader thread a moment to hit `try_send -> Full` and block.
        thread::sleep(Duration::from_millis(20));

        let received: Vec<(u16, bool)> = (0..6)
            .map(|_| match rx.recv().unwrap().unwrap() {
                Event::Mouse(mouse, ts) => (mouse.row, ts.is_some()),
                _ => panic!("expected mouse event"),
            })
            .collect();
        handle.join().unwrap();

        assert_eq!(
            received,
            vec![
                (1, true),
                (2, true),
                (3, true),
                (4, false),
                (5, false),
                (6, true),
            ]
        );
    }
}
