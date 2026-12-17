//! Userspace output driver for the shared, host-tested progress model.
use crate::progress_model::{
    plain_phase_line, plain_plan_line, AnsiEmitter, CrEmitter, Phase, ProgressMode, ProgressModel,
};
use std::io::{self, IsTerminal, Write};
use std::time::Instant;

pub fn auto_mode() -> ProgressMode {
    if io::stdout().is_terminal() {
        ProgressMode::CarriageReturn
    } else {
        ProgressMode::Plain
    }
}

pub struct Progress {
    model: ProgressModel,
    ansi: AnsiEmitter,
    cr: CrEmitter,
    start: Instant,
    live: bool,
    quiet: bool,
}
impl Progress {
    pub fn new(mode: ProgressMode, quiet: bool, packages: &[(String, u64)]) -> Self {
        let mut model = ProgressModel::new(mode, 0);
        model.plan(packages);
        if !quiet && mode == ProgressMode::Plain && !packages.is_empty() {
            println!("{}", plain_plan_line(packages.len(), model.total_bytes));
        }
        Self {
            model,
            ansi: AnsiEmitter::new(),
            cr: CrEmitter::new(),
            start: Instant::now(),
            live: false,
            quiet,
        }
    }
    fn out(text: &str) {
        let mut output = io::stdout().lock();
        let _ = output.write_all(text.as_bytes());
        let _ = output.flush();
    }
    fn clear(&mut self) {
        if self.live {
            let bytes = match self.model.mode {
                ProgressMode::Ansi => self.ansi.finish(&[]),
                ProgressMode::CarriageReturn => self.cr.clear(),
                ProgressMode::Plain => String::new(),
            };
            Self::out(&bytes);
            self.live = false;
        }
    }
    pub fn phase(&mut self, name: &str, phase: Phase) {
        self.model.begin_phase(name, phase);
        if self.quiet {
            return;
        }
        if self.model.mode == ProgressMode::Plain {
            let size = self
                .model
                .packages
                .iter()
                .find(|p| p.name == name)
                .map_or(0, |p| p.size);
            if let Some(line) = plain_phase_line(name, phase, size) {
                println!("{line}");
            }
        } else if phase == Phase::Unpack {
            if self.model.mode == ProgressMode::Ansi {
                Self::out(&self.ansi.begin());
            }
            self.live = true;
            self.unpack(name, 0, 0);
        }
    }
    pub fn unpack(&mut self, name: &str, done: u64, total: u64) {
        self.model.unpack_progress(name, done, total);
        let now = self.start.elapsed().as_millis().min(u64::MAX as u128) as u64;
        if !self.live || !self.model.redraw_due(now) {
            return;
        }
        let bytes = match self.model.mode {
            ProgressMode::Ansi => self.ansi.frame(&self.model.frame(now)),
            ProgressMode::CarriageReturn => self.cr.live(&self.model.cr_line(now)),
            ProgressMode::Plain => String::new(),
        };
        Self::out(&bytes);
    }
    pub fn complete(&mut self, name: &str, files: usize) {
        self.clear();
        self.model.complete_package(name, files);
        if !self.quiet {
            println!("ppkg: installed {name} ({files} files)");
        }
    }
}
impl Drop for Progress {
    fn drop(&mut self) {
        self.clear();
    }
}
