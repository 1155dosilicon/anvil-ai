//! Environment integration for Anvil on Windows x86_64.
//!
//! * [`tools`] – catalogue of managed tools and real-binary lookup.
//! * [`shim`] – creation of multicall shims in `ANVIL_HOME\bin`.
//! * [`dispatch`] – runtime resolution when `anvil.exe` is invoked as a tool name.
//! * [`net`] – connectivity probe used for automatic offline Cargo detection.
//! * [`process`] – child process timeouts and Windows Job Object lifecycle.
//! * [`rustup`] – `+toolchain` and `rust-toolchain.toml` routed to rustup's proxies.
//! * [`toolchain_config`] – Anvil's defaults written into the installed toolchains.
//! * [`userenv`] – persistent user PATH (`HKCU\Environment`).
//! * [`winpath`] – pure helper functions behind `userenv`.
//! * [`shell`] – `anvil env` script rendering (PowerShell / JSON).
//! * [`doctor`] – health checks and compile smoke tests.
//! * [`wincheck`] – Windows host checks (long paths, Developer Mode, disk space, PATH conflicts).

pub mod dispatch;
pub mod doctor;
pub mod error;
pub mod net;
pub mod process;
pub mod rustup;
pub mod shell;
pub mod shim;
pub mod toolchain_config;
pub mod tools;
pub mod userenv;
pub mod wincheck;
pub mod winpath;

pub use dispatch::{dispatch_multicall, ToolEnv};
pub use doctor::{run_doctor, DoctorOptions, DoctorReport, Status};
pub use error::{EnvError, Result};
pub use shim::{install_shims, remove_shims, ShimReport};
pub use tools::{ManagedTool, MANAGED_TOOLS, RETIRED_TOOLS, TOOLCHAINS};
pub use userenv::{
    apply_user_env, register_uninstall_entry, remove_user_env, unregister_uninstall_entry, user_env_configured,
    EnvChange, EnvMode, ENV_SANDBOX_VAR,
};
pub use wincheck::{PathConflict, WindowsEnvCheck};
