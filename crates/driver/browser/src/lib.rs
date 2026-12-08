//! The language server a web page runs, built for `wasm32-wasip1` as a
//! library the page keeps one instance of. Its one export, `receive`, reads
//! an LSP message from stdin and hands it to the server
//! (`lsp::server::Server`), then writes to stdout an object with the
//! `messages` to send for it and the `wait`, in milliseconds, after which
//! the page calls `receive` again with nothing on stdin so the files changed
//! meanwhile are checked; it is null when nothing waits. The server checks
//! and runs for `TARGET`, and the bundled libraries are inside the wasm
//! file, as a page has no disk. A program runs with `peeper/run` on an
//! instance of its own, so the page stops a run that never ends by ending
//! that instance. Very deep code can overflow wasm's stack, which ends the
//! instance; the page then starts another and sends it the files it holds.

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;
use std::time::Instant;

use lsp::server::Server;
use lsp_server::Message;
use machine::Machine;
use project::manifest;
use serde_json::json;

/// Every file of the bundled libraries, by its path in `_builtin_library`
/// (`core/src/global.peep`); build.rs lists them.
const LIBRARY_FILES: &[(&str, &str)] = include!(concat!(env!("OUT_DIR"), "/library_files.rs"));

/// Where the bundled libraries' files seem to be, beside the page's files.
const LIBRARY_ROOT: &str = "/";

/// The machine a page checks and runs for: what most programs are built for.
const TARGET: &str = "x86_64-linux";

thread_local! {
    /// The page's server: the export has no caller that could hold it, so
    /// the instance does, from the first message to the last.
    static SERVER: RefCell<Server> = RefCell::new({
        let (packages, texts) = bundled();
        let target = Machine::named(TARGET).expect("the target is a machine");
        Server::new(target, packages, texts)
    });
}

/// Handles the message on stdin, if there is one, then checks the files
/// whose wait has passed, and writes what to send and how long to wait.
#[unsafe(no_mangle)]
#[allow(unsafe_code)] // an export needs a fixed name; nothing in it is unsafe
pub extern "C" fn receive() {
    let mut input = String::new();
    if let Err(error) = std::io::stdin().read_to_string(&mut input) {
        eprintln!("peeper: cannot read the message: {error}");
        return;
    }
    let reply = SERVER.with_borrow_mut(|server| {
        let mut messages = Vec::new();
        if !input.is_empty() {
            match serde_json::from_str::<Message>(&input) {
                Ok(message) => messages = server.receive(message),
                // A bad message is the page's mistake; serving goes on.
                Err(error) => eprintln!("peeper: the message is not LSP: {error}"),
            }
        }
        if (server.deadline).is_some_and(|deadline| deadline <= Instant::now()) {
            messages.extend(server.check_pending());
        }
        let wait = (server.deadline).map(|deadline| {
            deadline
                .saturating_duration_since(Instant::now())
                .as_millis()
        });
        json!({ "messages": messages, "wait": wait })
    });
    println!("{reply}");
}

/// The bundled libraries, as a page has them: each library's name and src
/// folder, read from its peeper.toml inside the wasm file, and the text of
/// each of their files by its path beside the page's files.
fn bundled() -> (HashMap<String, PathBuf>, HashMap<PathBuf, String>) {
    // Each top folder of the libraries is a library, as on a disk.
    let mut folders: Vec<&str> = (LIBRARY_FILES.iter())
        .filter_map(|&(path, _)| path.split_once('/').map(|(folder, _)| folder))
        .collect();
    folders.sort();
    folders.dedup();
    let packages = project::library_packages(folders.into_iter().map(|name| {
        let folder = Path::new(LIBRARY_ROOT).join(name);
        let file = format!("{name}/{}", manifest::FILE_NAME);
        let manifest = match LIBRARY_FILES.iter().find(|&&(path, _)| path == file) {
            Some(&(_, text)) => manifest::parse(text, &folder.join(manifest::FILE_NAME)),
            None => Err(manifest::not_found(&folder)),
        };
        (folder, manifest)
    }))
    .expect("build.rs embeds the bundled libraries whole");
    let texts = (LIBRARY_FILES.iter())
        .map(|&(path, text)| (Path::new(LIBRARY_ROOT).join(path), text.to_string()))
        .collect();
    (packages, texts)
}

#[cfg(test)]
mod tests;
