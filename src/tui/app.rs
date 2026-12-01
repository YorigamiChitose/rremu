//! TuiApp：TUI 主循环 + 终端管理 + 事件分发。

use std::io::{self, Stdout, stdout};
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

use crate::machine::{FramebufferFrame, Machine, RunResult};

use crate::tui::render;
use crate::tui::speed::{FULL_BATCH, SpeedTier};

type TuiTerminal = Terminal<CrosstermBackend<Stdout>>;

/// 统一帧预算：约 30fps。
const FRAME_BUDGET: Duration = Duration::from_millis(33);

pub struct TuiApp {
    machine: Machine,
    running: bool,
    exited: bool,
    speed: SpeedTier,
    input_mode: bool,
    fb_view: bool,
    should_quit: bool,
    exit_code: i32,
    /// 模拟故障原因（不可恢复错误时设置）。
    fault_reason: Option<String>,
    /// 帧缓冲缓存：仅当 dirty 时从设备拷入，render 读缓存。
    fb_cache: Vec<u32>,
    fb_dims: (u32, u32),
    /// 统一配置（dump 路径等）。
    cfg: crate::config::Config,
    /// 面板信息档位（`p` 单键循环）：0=全开 1=关指令 2=关指令+读写 3=全关。
    panel_level: u8,
    /// 最近一次实测执行速度（instructions/s），暂停时保留最后测量值。
    actual_ips: f64,
    /// 速度测量的采样窗口起点（时间, instret）。
    speed_sample: Option<(Instant, u64)>,
    /// single 档上一次单步的时间。
    last_single_step: Option<Instant>,
}

impl TuiApp {
    pub fn new(machine: Machine, cfg: crate::config::Config) -> Self {
        Self {
            machine,
            running: false,
            exited: false,
            speed: SpeedTier::Single,
            input_mode: false,
            fb_view: false,
            should_quit: false,
            exit_code: 0,
            fault_reason: None,
            fb_cache: Vec::new(),
            fb_dims: (0, 0),
            cfg,
            panel_level: 0,
            actual_ips: 0.0,
            speed_sample: None,
            last_single_step: None,
        }
    }

    /// 将当前机器状态写入 `cfg.paths().dump_on_exit`（TUI 下静默，失败忽略）。
    fn write_dump(&self) {
        let Some(path) = self.cfg.paths().dump_on_exit.as_deref() else {
            return;
        };
        let elf = self
            .cfg
            .paths()
            .elf
            .as_deref()
            .map(crate::machine::dump::ElfRef::from_path);
        if let Ok(json) = self.machine.dump(elf).to_json() {
            let _ = std::fs::write(path, json);
        }
    }

    /// 启动终端 → 主循环 → 清理；返回退出码。
    pub fn run(mut self) -> io::Result<i32> {
        let mut terminal = setup_terminal()?;
        let result = self.run_loop(&mut terminal);
        let _ = teardown_terminal(&mut terminal);
        result?;
        Ok(self.exit_code)
    }

    fn run_loop(&mut self, terminal: &mut TuiTerminal) -> io::Result<()> {
        while !self.should_quit {
            let frame_start = Instant::now();

            // 非运行时：poll 到帧预算（30fps 节奏，按键即时响应）；
            // 运行时：poll(ZERO) 取走已排队按键，首个按键后即回到执行。
            let poll_timeout = if self.running {
                Duration::ZERO
            } else {
                FRAME_BUDGET.saturating_sub(frame_start.elapsed())
            };
            while event::poll(poll_timeout)? {
                if let Event::Key(k) = event::read()? {
                    self.handle_key(k);
                }
                if self.running {
                    break;
                }
            }

            if self.should_quit {
                break;
            }

            if self.running {
                self.tick_machine(frame_start);
                // 帧节奏：Steps 档每帧恰好一批，提前完成则等满预算；
                // Full 档在预算内循环，通常已用满。
                let elapsed = frame_start.elapsed();
                if elapsed < FRAME_BUDGET {
                    std::thread::sleep(FRAME_BUDGET - elapsed);
                }
            }

            // UART 全屏时 framebuffer 面板不可见，停止同步其缓存。
            if self.fb_view && self.panel_level < 3 {
                self.sync_fb_cache();
            }
            // 档位 ≥2 时内存事件面板不可见，用不克隆事件环的轻量快照。
            let snap = if self.panel_level >= 2 {
                self.machine.snapshot_compact()
            } else {
                self.machine.snapshot()
            };
            // 档位 ≥1（关指令面板）时不做反汇编采集（省去内存 peek 与格式化）
            let disasm = if self.panel_level < 1 {
                self.collect_disasm(snap.pc)
            } else {
                Vec::new()
            };
            self.update_actual_speed(Instant::now(), snap.csrs.minstret);
            let fb = if self.fb_view {
                Some(FramebufferFrame {
                    width: self.fb_dims.0,
                    height: self.fb_dims.1,
                    pixels: &self.fb_cache,
                })
            } else {
                None
            };
            let data = render::RenderData {
                snap: &snap,
                disasm: &disasm,
                fb: fb.as_ref(),
                speed: self.speed,
                actual_ips: self.actual_ips,
                running: self.running,
                input_mode: self.input_mode,
                fb_view: self.fb_view,
                terminal: self.machine.terminal(),
                panel_level: self.panel_level,
            };
            terminal.draw(|f| render::draw(f, &data))?;
        }
        Ok(())
    }

    /// 维护实测执行速度：500ms 采样窗口，暂停时保留最后测量值。
    fn update_actual_speed(&mut self, now: Instant, instret: u64) {
        const WINDOW: Duration = Duration::from_secs(1);
        if !self.running {
            self.speed_sample = None;
            return;
        }
        let Some((last_time, last_instret)) = self.speed_sample else {
            self.speed_sample = Some((now, instret));
            return;
        };
        let elapsed = now.duration_since(last_time);
        if elapsed < WINDOW {
            return;
        }
        let delta = instret.saturating_sub(last_instret);
        self.actual_ips = delta as f64 / elapsed.as_secs_f64();
        self.speed_sample = Some((now, instret));
    }

    /// 切换速度档并重置测量窗口，避免新旧档位混入同一采样。
    fn set_speed(&mut self, speed: SpeedTier) {
        self.speed = speed;
        self.actual_ips = 0.0;
        self.speed_sample = None;
        self.last_single_step = None;
    }

    /// 推进机器：single 每秒一条；其余档位按峰值速度的固定占比执行。
    fn tick_machine(&mut self, frame_start: Instant) {
        let Some(duty) = self.speed.duty() else {
            // single：每秒只执行一条
            let now = Instant::now();
            let due = match self.last_single_step {
                None => true,
                Some(last) => now.duration_since(last) >= Duration::from_secs(1),
            };
            if due {
                self.last_single_step = Some(now);
                let rr = self.machine.step_n(1);
                self.apply_run_result(rr);
            }
            return;
        };

        // slow/middle/fast/full：在帧预算的 duty 比例内全速执行，剩余时间空闲。
        let budget = FRAME_BUDGET.mul_f64(duty);
        while self.running && frame_start.elapsed() < budget {
            let rr = self.machine.step_n(FULL_BATCH);
            self.apply_run_result(rr);
        }
    }

    /// 统一处理执行结果（tick_machine 与 single_step 共用）。
    fn apply_run_result(&mut self, rr: RunResult) {
        match rr {
            RunResult::Exited { code } => {
                self.running = false;
                self.exited = true;
                self.exit_code = code;
                // 不设 should_quit：程序结束后 TUI 保持打开，让用户查看
                // 最终寄存器/内存状态，按 q 退出。
                self.write_dump();
            }
            RunResult::Faulted { reason } => {
                self.running = false;
                self.fault_reason = Some(reason);
                self.write_dump();
            }
            RunResult::HitBreakpoint { .. } | RunResult::HitWatchpoint { .. } => {
                self.running = false;
            }
            RunResult::Paused => {}
        }
    }

    /// 同步帧缓冲缓存：首次开启/尺寸变化时全量拉取，否则仅在 dirty 时拷贝。
    fn sync_fb_cache(&mut self) {
        if !self.fb_view {
            return;
        }
        let Some((width, height)) = self.machine.framebuffer_dimensions() else {
            return;
        };
        if self.fb_dims != (width, height) {
            // 全量拉取（不清 dirty），保证开启即有画面。
            if let Some(frame) = self.machine.framebuffer_full_frame() {
                self.fb_dims = (frame.width, frame.height);
                self.fb_cache = frame.pixels.to_vec();
            }
            return;
        }
        if let Some(frame) = self.machine.framebuffer_dirty_frame() {
            self.fb_cache.copy_from_slice(frame.pixels);
        }
    }

    /// 反汇编：pc 前 4 后 12（最坏 4 字节/条 → 前扫 16 字节）。
    fn collect_disasm(&mut self, pc: u32) -> Vec<crate::machine::DisasmLine> {
        let start = pc.saturating_sub(16);
        let end = pc.saturating_add(48);
        self.machine.disasm_range(start, end, 17, pc)
    }

    fn handle_key(&mut self, key: KeyEvent) {
        if self.input_mode {
            self.handle_input_mode_key(key);
            return;
        }
        // Ctrl+C quits (safety valve in raw mode) — 仅命令模式生效；
        // input mode 下 Ctrl+C 由 handle_input_mode_key 映射为 0x03 传给程序。
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.should_quit = true;
            return;
        }
        match key.code {
            KeyCode::Char('q') => self.should_quit = true,
            KeyCode::Char(' ') if !self.exited && self.fault_reason.is_none() => {
                // Space: toggle run/pause (程序已退出或故障则忽略)
                self.running = !self.running;
            }
            KeyCode::Char('s') if !self.exited && self.fault_reason.is_none() => {
                // Single step: pause + one instruction
                self.running = false;
                self.single_step();
            }
            KeyCode::Char('f') if !self.exited && self.fault_reason.is_none() => {
                // 直达 full 档
                self.set_speed(SpeedTier::Full);
                self.running = true;
            }
            KeyCode::Char('i') if !self.exited && self.fault_reason.is_none() => {
                // Enter UART input mode
                self.input_mode = true;
            }
            KeyCode::Char('r') => {
                // Reset machine → 清除退出状态，可重新运行
                if self.machine.reset().is_ok() {
                    self.exited = false;
                    self.running = false;
                    self.exit_code = 0;
                    self.fault_reason = None;
                    self.input_mode = false;
                    // 缓存失效：下一帧按重置后的设备全量重填
                    self.fb_dims = (0, 0);
                    self.fb_cache.clear();
                    self.actual_ips = 0.0;
                    self.speed_sample = None;
                    self.last_single_step = None;
                }
            }
            KeyCode::Char('b') => {
                // Toggle framebuffer view
                self.fb_view = !self.fb_view;
            }
            KeyCode::Char('p') => {
                // 单键循环面板信息档：full → no-insn → no-insn,io → min
                self.panel_level = (self.panel_level + 1) % 4;
            }
            KeyCode::Char('D') => {
                // 手动写 dump（仅在配置了 --dump-on-exit 路径时）
                self.write_dump();
            }
            KeyCode::Left => {
                // Speed down
                self.set_speed(self.speed.prev());
            }
            KeyCode::Right => {
                // Speed up
                self.set_speed(self.speed.next());
            }
            _ => {}
        }
    }

    /// Execute a single instruction (for `s` key).
    fn single_step(&mut self) {
        let rr = self.machine.step_n(1);
        self.apply_run_result(rr);
    }

    fn handle_input_mode_key(&mut self, key: KeyEvent) {
        if key.code == KeyCode::Esc {
            self.input_mode = false;
            return;
        }
        if let Some(b) = key_to_byte(key) {
            self.machine.uart_push_input(b);
        }
    }
}

/// crossterm KeyEvent → UART 字节映射（CLI 与 TUI 各持一份，刻意不抽公共 crate）。
///
/// 规则：
/// - 可打印 ASCII 0x20..=0x7E（无 Alt）→ 该字节
/// - Ctrl+A..Z（无 Alt，大小写不敏感）→ 0x01..=0x1A
/// - Enter → 0x0A、Backspace → 0x7F、Tab → 0x09
/// - Esc → None（由调用方当退出信号）
/// - 其余（F1-F12、方向键、Alt 修饰、非 ASCII）→ None 忽略
fn key_to_byte(key: KeyEvent) -> Option<u8> {
    if key.modifiers.contains(KeyModifiers::ALT) {
        return None;
    }
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Enter => Some(b'\n'),
        KeyCode::Tab => Some(b'\t'),
        KeyCode::Backspace => Some(0x7F),
        KeyCode::Char(c) if ctrl => {
            let lc = c.to_ascii_lowercase();
            if lc.is_ascii_lowercase() {
                Some((lc as u8) - b'a' + 1)
            } else {
                None
            }
        }
        KeyCode::Char(c) => {
            if c.is_ascii() {
                let b = c as u8;
                if (0x20..=0x7E).contains(&b) {
                    return Some(b);
                }
            }
            None
        }
        _ => None,
    }
}

fn setup_terminal() -> io::Result<TuiTerminal> {
    enable_raw_mode()?;
    let mut stdout = stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    Terminal::new(backend)
}

fn teardown_terminal(terminal: &mut TuiTerminal) -> io::Result<()> {
    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    Ok(())
}
