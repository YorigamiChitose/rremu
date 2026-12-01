//! rremu：RV32IMAFDC_Zicsr 单周期 RISC-V 模拟器与调试器。
//!
//! 单 crate 布局：各模块按职责分层，`main.rs` 是唯一 composition root。
//!
//! ```text
//! main (rremu bin)       clap 解析、配置解析、设备映射、前端选择
//! ├── cli                REPL 调试器（rustyline + expr）
//! ├── tui                TUI（ratatui + crossterm）
//! └── window             独立窗口（minifb）
//! config                 统一配置：默认值 + Overrides + resolve
//! machine                Machine/快照/断点/监视点/事件环/dump
//! ├── cpu                CPU 状态与执行循环、trap
//! │   └── fp             IEEE-754 softfloat（零依赖、整数实现）
//! ├── devices            ram / uart / clint / plic / rtc / syscon / framebuffer
//! └── loader             ELF32 解析（零 IO）
//! bus                    BusDevice/Bus 路由、EmuEvent/EventSink
//! isa                    类型、指令枚举、CSR 常量、反汇编 Display
//! decode                 解码（纯函数）
//! expr                   调试表达式解析与求值
//! ```

pub mod bus;
pub mod cli;
pub mod config;
pub mod cpu;
pub mod decode;
pub mod devices;
pub mod expr;
pub mod fp;
pub mod isa;
pub mod loader;
pub mod machine;
pub mod tui;
pub mod window;
