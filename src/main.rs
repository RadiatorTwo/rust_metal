//! Gun Metal recompiled: compiles the player's Gunmetal.exe and runs it.
//!
//!     gunmetal [game folder]
//!
//! Without a path: `game_files` in the current folder.
//!
//! A release build is a Windows program without a console window: until the game's window
//! opens, a small window (`splash`) shows what happens; messages go to the console it was
//! started from, else to gunmetal.log next to the program.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use rust_metal::discover::{Code, Program};
use rust_metal::game::Game;
use rust_metal::jit::{self, compile_cached};
use rust_metal::smc::Smc;
use rust_metal::splash;
use sha2::{Digest, Sha256};
use std::path::PathBuf;

/// mimalloc: the Direct3D worker frees what the game's thread allocates for every recorded
/// call (~4000 a picture); with the system heap that cost ~0.1 us a call.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;
use std::time::Instant;

/// Without a console window of our own: messages to the console we were started from (or
/// wherever they were redirected), else to gunmetal.log next to the program.
#[cfg(windows)]
fn output() {
    use std::os::windows::io::IntoRawHandle;
    use windows_sys::Win32::System::Console::*;
    unsafe {
        if !GetStdHandle(STD_ERROR_HANDLE).is_null() {
            return;
        }
        let out = if AttachConsole(ATTACH_PARENT_PROCESS) != 0 {
            std::fs::OpenOptions::new().write(true).open("CONOUT$").ok()
        } else {
            let log = std::env::current_exe().ok().and_then(|p| Some(p.parent()?.join("gunmetal.log")));
            log.and_then(|p| std::fs::File::create(p).ok())
        };
        if let Some(f) = out {
            let h = f.into_raw_handle();
            SetStdHandle(STD_OUTPUT_HANDLE, h as _);
            SetStdHandle(STD_ERROR_HANDLE, h as _);
        }
    }
}

#[cfg(not(windows))]
fn output() {}

fn main() {
    output();
    // a panic before the game's window opens is shown in the start window
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        hook(info);
        let msg = info
            .payload()
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| info.payload().downcast_ref::<&str>().copied())
            .unwrap_or("unknown error");
        splash::fail(&format!("The game could not start:\n{msg}"));
    }));
    // guest calls nest on the host stack like the original's: run on a thread with a large one
    let code = std::thread::Builder::new().stack_size(256 << 20).spawn(run).unwrap().join().unwrap();
    std::process::exit(code);
}

fn run() -> i32 {
    splash::show();
    splash::status("Loading the game...");
    let dir = PathBuf::from(std::env::args().nth(1).unwrap_or_else(|| "game_files".into()));
    let dir = std::fs::canonicalize(&dir).unwrap_or(dir);
    let game = match Game::load(&dir) {
        Ok(g) => g,
        Err(e) => {
            splash::fail(&format!("The game files are not in {}:\n{e}", dir.display()));
            return 1;
        }
    };
    jit::on_progress(compile_progress);
    let t = Instant::now();
    splash::progress("Decoding the game's functions...", 0.0);
    let mut code = Code::new(&game.all);
    let ranges = game.functions(&mut code);
    let prog = Program::build(&mut code, &ranges);
    let smc = Smc::find(&prog, &mut code);
    let found = t.elapsed().as_millis();
    // the machine code is kept in the game folder, for this program and this file
    let cache = dir.join("compiled.bin");
    // the tick thread needs the pages generated code writes (rt::marking) and its hooks
    rust_metal::rt::set_marking(rust_metal::platform::world::mode(&dir) != rust_metal::platform::world::Mode::Off);
    rust_metal::rt::set_x87_exact(rust_metal::platform::x87_exact(&dir));
    let hooks = rust_metal::platform::hooks();
    let key = cache_key(&game, &hooks);
    let compiled = compile_cached(&prog, &smc, &mut code, &hooks, key.map(|k| (cache.as_path(), k)));
    let st = &compiled.stats;
    if st.cached {
        eprintln!("compiled code of {} functions loaded in {} ms", st.functions, t.elapsed().as_millis());
    } else {
        eprintln!(
            "compiled {} functions in {} ms (finding them {found}, lifting {}, compiling {})",
            st.functions,
            t.elapsed().as_millis(),
            st.lift_ms,
            st.compile_ms
        );
    }
    splash::progress("Starting the game...", 1.0);
    let code = rust_metal::platform::run_game(&game, dir);
    drop(compiled);
    code as i32
}

/// The start window's bar over compiling: decoding the functions takes about the first 15 %,
/// lifting the next 25 %, compiling on every core most of the rest (as measured on first
/// starts; linking the cached code is quick).
/// Only compiling counts the functions: lifting goes through the same ones before, and a count
/// in both looked as if it started again.
fn compile_progress(step: jit::Step, done: usize, total: usize) {
    let part = done as f32 / total.max(1) as f32;
    let (text, fill) = match step {
        jit::Step::Lift => ("Translating the game's code...".to_string(), 0.15 + 0.25 * part),
        jit::Step::Compile => (format!("Compiling the game's code... {done} of {total} functions"), 0.40 + 0.57 * part),
        jit::Step::Link => ("Linking the compiled code...".to_string(), 0.97),
    };
    splash::progress(&text, fill);
}

/// What the compiled code depends on: this program (any change to the recompiler) and the
/// game's file. None when our own file cannot be read.
fn cache_key(game: &Game, hooks: &[(u32, rust_metal::rt::Hook)]) -> Option<[u8; 32]> {
    let own = std::fs::read(std::env::current_exe().ok()?).ok()?;
    let mut h = Sha256::new();
    h.update(&own);
    h.update(&game.all.data);
    // which functions are hooked changes the compiled code (GUNMETAL_TRACE_LIFE)
    for (a, _) in hooks {
        h.update(a.to_le_bytes());
    }
    h.update([rust_metal::rt::marking() as u8, rust_metal::rt::x87_exact() as u8]);
    Some(h.finalize().into())
}
