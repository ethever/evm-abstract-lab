//! Control the supervisor from stdin. Worker protocol traffic uses private sockets.
use super::{
    Job, Pool, Schedule,
    affinity::{Affinity, Profile},
    available_memory,
    worker::Protocol,
};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use std::{
    io::{self, IsTerminal, Write},
    os::unix::net::UnixStream,
    thread,
    time::{Duration, Instant},
};

const HELP: &str = "cores N  使用 N 个核心　 half  半载　 full  满载　 status  进度和并发　 quit  提交当前分组后退出　 help  帮助";
const TICK: Duration = Duration::from_secs(1);

// Each new process can grow to the full per-runtime ceiling. Ramp up gradually
// and drain excess lanes under pressure; running jobs keep their deadlines.
fn full_target(current: usize, max: usize, memory: u64, available: Option<u64>) -> usize {
    let current = current.min(max);
    let Some(available) = available else {
        return current;
    };
    let reserve = memory.saturating_mul(2);
    if available < reserve {
        return current.div_ceil(2);
    }
    let new_jobs = (available - reserve) / memory;
    current.saturating_add(new_jobs.min(4) as usize).min(max)
}

struct Console<'a> {
    cpus: &'a Affinity,
    schedule: &'a Schedule<Job>,
    half_jobs: usize,
    mode: Profile,
    memory: u64,
}

impl Console<'_> {
    fn ceiling(&self, mode: Profile) -> usize {
        match mode {
            Profile::Half => self.half_jobs,
            Profile::Full => self.schedule.max_jobs(),
            Profile::Cores(count) => count.get(),
        }
    }

    fn tick(&self) -> io::Result<()> {
        if self.mode != Profile::Half {
            let (current, _) = self.schedule.snapshot();
            self.schedule.set_jobs(full_target(
                current,
                self.ceiling(self.mode),
                self.memory,
                available_memory(),
            ))?;
        }
        Ok(())
    }

    fn switch(&mut self, mode: Profile) -> io::Result<()> {
        if self.mode == mode {
            return Ok(());
        }
        let (old, _) = self.schedule.snapshot();
        let ceiling = self.ceiling(mode);
        if mode == Profile::Half || old > ceiling {
            self.schedule.set_jobs(ceiling)?;
        }
        if let Err(err) = self.cpus.apply_tree(mode) {
            self.cpus.apply_tree(self.mode)?;
            self.schedule.set_jobs(old)?;
            return Err(err);
        }
        self.mode = mode;
        self.tick()
    }

    fn status(&self, pool: &Pool<'_>) {
        let (target, active) = self.schedule.snapshot();
        let (processed, passed, failed) = pool.progress.snapshot();
        let ceiling = self.ceiling(self.mode);
        let mode = match self.mode {
            Profile::Half => "half".to_owned(),
            Profile::Full => "full".to_owned(),
            Profile::Cores(count) => format!("cores {count}"),
        };
        let passed_label = match pool.worker.protocol {
            Protocol::V1 => "严格通过",
            Protocol::V2 => "完成",
        };
        eprintln!(
            "模式 {mode} | CPU {} | worker 目标 {target}/{ceiling}，在途 {active} | 本次已核对 {processed}，{passed_label} {passed}，失败 {failed}",
            self.cpus.describe(self.mode)
        );
    }

    fn command(&mut self, line: &[u8], pool: &Pool<'_>) -> io::Result<bool> {
        let text = String::from_utf8_lossy(line);
        let mut words = text.split_whitespace();
        match (words.next(), words.next(), words.next()) {
            (Some("cores"), Some(value), None) => {
                let count = value
                    .bytes()
                    .all(|b| b.is_ascii_digit())
                    .then(|| value.parse::<usize>().ok())
                    .flatten();
                if let Some(mode) = count.and_then(|n| self.cpus.count_profile(n).ok()) {
                    self.switch(mode)?;
                    self.status(pool);
                } else {
                    eprintln!("核数必须是 1..={} 的整数", self.schedule.max_jobs());
                }
            }
            (Some("cores"), _, _) => eprintln!(
                "用法：cores N，其中 N 为 1..={} 的整数",
                self.schedule.max_jobs()
            ),
            (Some("half"), None, None) => {
                self.switch(Profile::Half)?;
                self.status(pool);
            }
            (Some("full"), None, None) => {
                self.switch(Profile::Full)?;
                self.status(pool);
            }
            (Some("status"), None, None) => self.status(pool),
            (Some("help" | "?"), None, None) => eprintln!("{HELP}"),
            (Some("quit" | "exit"), None, None) => return Ok(false),
            (None, _, _) => (),
            _ => eprintln!("未知命令。{HELP}"),
        }
        Ok(true)
    }

    fn listen(&mut self, pool: &Pool<'_>, done: &UnixStream) -> io::Result<()> {
        let stdin = io::stdin();
        let prompt = || -> io::Result<()> {
            if stdin.is_terminal() {
                let prompt = match pool.worker.protocol {
                    Protocol::V1 => "strict> ",
                    Protocol::V2 => "corpus> ",
                };
                eprint!("{prompt}");
                io::stderr().flush()?;
            }
            Ok(())
        };
        eprintln!("{HELP}");
        self.status(pool);
        prompt()?;
        let mut line = Vec::new();
        let mut oversized = false;
        let mut input = [0; 512];
        let mut next_tick = Instant::now() + TICK;
        loop {
            if Instant::now() >= next_tick {
                self.tick()?;
                next_tick = Instant::now() + TICK;
            }
            let mut fds = [
                PollFd::new(done, PollFlags::IN),
                PollFd::new(&stdin, PollFlags::IN),
            ];
            let wait = Timespec::try_from(next_tick.saturating_duration_since(Instant::now()))
                .expect("subsecond tick");
            match poll(&mut fds, Some(&wait)) {
                Err(rustix::io::Errno::INTR) => continue,
                result => {
                    result?;
                }
            }
            // Batch EOF or an error wakes a terminal waiting at an idle prompt.
            if !fds[0].revents().is_empty() {
                return Ok(());
            }
            if fds[1].revents().is_empty() {
                continue;
            }
            let size = match rustix::io::read(&stdin, &mut input[..]) {
                Err(rustix::io::Errno::INTR) => continue,
                result => result?,
            };
            if size == 0 {
                if !oversized && !line.is_empty() {
                    self.command(&line, pool)?;
                }
                break;
            }
            for byte in &input[..size] {
                if *byte == b'\n' {
                    if oversized {
                        eprintln!("命令过长。{HELP}");
                    } else if !self.command(&line, pool)? {
                        self.schedule.drain();
                        eprintln!("正在提交已接收的分组…");
                        return Ok(());
                    }
                    line.clear();
                    oversized = false;
                    prompt()?;
                } else if line.len() < 256 {
                    line.push(*byte);
                } else {
                    oversized = true;
                }
            }
        }
        self.schedule.drain();
        eprintln!("输入已结束，正在提交已接收的分组…");
        Ok(())
    }
}

pub(super) fn run(
    pool: &Pool<'_>,
    schedule: &Schedule<Job>,
    cpus: &Affinity,
    half_jobs: usize,
    initial_mode: Profile,
) -> io::Result<Option<(u64, u64, u64)>> {
    let (done, signal) = UnixStream::pair()?;
    let mut batch = None;
    let mut console_result = Ok(());
    thread::scope(|scope| -> io::Result<()> {
        let abort = schedule.abort_on_drop();
        let batch = &mut batch;
        thread::Builder::new()
            .name("batch-feed".into())
            .spawn_scoped(scope, move || {
                let _signal_on_drop = signal;
                *batch = Some(pool.execute(schedule));
            })?;
        let mut console = Console {
            cpus,
            schedule,
            half_jobs,
            memory: pool.memory,
            mode: initial_mode,
        };
        console_result = console.listen(pool, &done);
        if console_result.is_err() {
            schedule.drain();
        }
        abort.disarm();
        Ok(())
    })?;
    let batch = batch.ok_or_else(|| io::Error::other("batch supervisor returned no result"))??;
    console_result?;
    Ok(batch)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_mode_admits_gradually_and_drains_when_memory_is_tight() {
        assert_eq!(full_target(8, 64, 4, Some(100)), 12);
        assert_eq!(full_target(8, 64, 4, Some(12)), 9);
        assert_eq!(full_target(8, 64, 4, Some(8)), 8);
        assert_eq!(full_target(8, 64, 4, Some(7)), 4);
        assert_eq!(full_target(1, 64, 4, Some(0)), 1);
        assert_eq!(full_target(63, 64, 4, Some(99)), 64);
        assert_eq!(full_target(8, 64, 4, None), 8);
        assert_eq!(full_target(12, 3, 4, None), 3);
        assert_eq!(full_target(12, 3, 4, Some(7)), 2);
        assert_eq!(full_target(1, 3, 4, Some(100)), 3);
    }
}
