//! Runs automatic updates on the main run loop: a check every few hours while enabled, and
//! nothing otherwise.
use std::time::Duration;

use cgs::updates::{Automatic, Next, Outcome, Result, Schedule, Status, Task, idle_time};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::common::config::Settings;
use crate::sys::timer::Timer;
use crate::sys::updates::UPDATES;

pub struct Updater {
    schedule: Schedule,
    timer: Timer,
    results: (
        UnboundedSender<Result<Outcome>>,
        UnboundedReceiver<Result<Outcome>>,
    ),
}

impl Updater {
    pub fn new(settings: &Settings) -> Self {
        let mut updater = Self {
            schedule: Schedule::default(),
            timer: Timer::manual().with_tolerance(Duration::from_secs(10)),
            results: unbounded_channel(),
        };
        updater.configure(settings);
        updater
    }

    pub fn configure(&mut self, settings: &Settings) {
        let automatic = Automatic {
            download: settings.auto_download_updates,
            install: settings.auto_install_updates,
            restart: settings.auto_restart_after_updates,
        };
        if let Some(delay) = self.schedule.allow(automatic.supported(&UPDATES)) {
            self.timer.set_next_fire(delay);
        }
    }

    /// An update waiting to be installed.
    pub fn status(&self) -> Option<Status> { self.schedule.status() }

    /// Returns when `status` may have changed. Safe to drop and call again between events.
    pub async fn changed(&mut self) {
        loop {
            tokio::select! {
                Some(()) = self.timer.next() => match self.schedule.tick(idle_time()) {
                    Next::Wait(delay) => self.timer.set_next_fire(delay),
                    Next::Run(task) => self.start(task),
                },
                Some(result) = self.results.1.recv() => {
                    return self.timer.set_next_fire(self.schedule.finish(result));
                }
            }
        }
    }

    /// Take the step that the menu offers.
    pub fn proceed(&mut self) {
        if let Some(task) = self.schedule.proceed(&UPDATES) {
            self.start(task);
        }
    }

    fn start(&self, task: Task) {
        let results = self.results.0.clone();
        std::thread::spawn(move || drop(results.send(task.run(&UPDATES))));
    }
}
