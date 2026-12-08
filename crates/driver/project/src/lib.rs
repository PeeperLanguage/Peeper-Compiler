//! Reads the source files of a program in parallel, resolves their imports,
//! and orders the modules so each comes after the modules it imports. `find`
//! gives the packages and entry file of a project folder or a single file.

pub mod entries;
mod loading;
pub mod manifest;
pub mod names;
mod order;
mod packages;

use std::collections::HashMap;
use std::collections::HashSet;
use std::ffi::OsString;
use std::io::ErrorKind;
use std::io::Write;
use std::panic::AssertUnwindSafe;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::path::Prefix;
use std::sync::Mutex;
use std::sync::mpsc;

use diagnostics::Diagnostic;
use ids::ModuleId;
use model::program::Program;
use packages::SOURCE_EXTENSION;
use packages::file_of;
use packages::import_path_of;
use packages::is_source_file;

use crate::loading::Job;
use crate::loading::load_module;
use crate::order::sort_modules;
use source::Owner;

/// Imported by every module except itself.
const PRELUDE_PATH: &str = "core:global";
/// The folder of an installation that holds the bundled libraries;
/// scripts/build.sh and .github/workflows/release.yml spell it too.
pub const LIBRARIES_FOLDER: &str = "libs";

/// The folder of a package that holds its source files.
const SOURCE_FOLDER: &str = "src";

/// What `load` needs to check a project folder or a single file.
pub struct Project {
    /// Each package's name mapped to the folder holding its source files: the
    /// bundled libraries, and the project's own. For example "myapp" to
    /// <project>/src and "core" to <installation>/libs/core/src; an import
    /// "myapp:utils/file" names <project>/src/utils/file.peep.
    pub packages: HashMap<String, PathBuf>,
    /// The file the program starts at; `None` for a library, whose every
    /// source file is loaded.
    pub entry: Option<PathBuf>,
    pub root: PathBuf, // the project folder, or the folder of the file
    pub name: String,  // the project's package name, or the file's name without `.peep`
}

/// The one spelling of `path` that files are found and compared by:
/// absolute, without `.` and `..` parts, and on Windows with an upper case
/// drive letter and no `\\?\` prefix. `..` is read as text, as Go's
/// `filepath.Clean` does: symbolic links are not followed. Every path from
/// outside goes through it: the command line's, the libraries folder's and
/// each file an editor names.
pub fn canonical_path(path: &Path) -> std::io::Result<PathBuf> {
    let mut canonical = PathBuf::new();
    for part in std::path::absolute(path)?.components() {
        match part {
            Component::Prefix(prefix) => canonical.push(match prefix.kind() {
                Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
                    OsString::from(format!("{}:", letter.to_ascii_uppercase() as char))
                }
                Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
                    let mut unc = OsString::from(r"\\");
                    unc.push(server);
                    unc.push(r"\");
                    unc.push(share);
                    unc
                }
                _ => prefix.as_os_str().to_os_string(),
            }),
            Component::CurDir => {}
            Component::ParentDir => _ = canonical.pop(), // never past the root
            part => canonical.push(part),
        }
    }
    Ok(canonical)
}

/// The text a source file's `path`, one `canonical_path` gives, is shown and
/// told apart by: its parts joined with `/` on every system, which Windows
/// reads too, so messages, panics and debug info read the same on each.
pub fn path_text(path: &Path) -> String {
    path.to_string_lossy()
        .replace(std::path::MAIN_SEPARATOR, "/")
}

/// The project at `path`: a folder holding peeper.toml, whose program starts
/// at src/main.peep and whose library is each file of src, or a single file,
/// checked on its own with no imports.
/// `libraries` holds the bundled libraries, one folder each. The outer error
/// is a full message about `path` or `libraries`, which could not be read;
/// the inner one is why the project file gives no project (`project_in`).
pub fn find(path: &Path, libraries: &Path) -> Result<Result<Project, Diagnostic>, String> {
    let path = canonical_path(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let is_dir = std::fs::metadata(&path)
        .map_err(|error| format!("{}: {error}", path.display()))?
        .is_dir();
    let packages = bundled_libraries(libraries)?;
    if !is_dir {
        return Ok(Ok(lone_file(path, packages)));
    }
    let manifest = manifest::read(&path);
    Ok(project_in(path, manifest, packages))
}

/// The project of `file` alone, in no project's folder, beside the bundled
/// libraries `packages`: it is checked on its own and cannot import.
pub fn lone_file(file: PathBuf, packages: HashMap<String, PathBuf>) -> Project {
    let root = file.parent().unwrap_or(Path::new("")).to_path_buf();
    let name = file
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    Project {
        packages,
        entry: Some(file),
        root,
        name,
    }
}

/// The project in the folder `root`, which `manifest`, what reading its
/// project file gave, describes, beside the bundled libraries `packages`. A
/// library of a bundled library's name is that library being worked on, so
/// it takes its place. When the project file gives no project, the error is
/// its one diagnostic, whose message names the file.
pub fn project_in(
    root: PathBuf,
    manifest: Result<manifest::Manifest, String>,
    mut packages: HashMap<String, PathBuf>,
) -> Result<Project, Diagnostic> {
    let invalid = |message| Diagnostic::new(diagnostics::INVALID_PROJECT_FILE, message);
    let manifest = manifest.map_err(invalid)?;
    let library = manifest.build == manifest::Build::Library;
    if !library && packages.contains_key(&manifest.name) {
        let file = root.join(manifest::FILE_NAME);
        return Err(invalid(format!(
            "{}: project name `{}` is taken by a bundled library",
            file.display(),
            manifest.name
        )));
    }
    let source = root.join(SOURCE_FOLDER);
    let entry = (!library).then(|| entry(&source));
    packages.insert(manifest.name.clone(), source);
    Ok(Project {
        packages,
        entry,
        root,
        name: manifest.name,
    })
}

/// The entry file of the package whose source folder is `source`.
fn entry(source: &Path) -> PathBuf {
    source.join(format!("main{SOURCE_EXTENSION}"))
}

/// The entry file a new project starts with.
const NEW_PROJECT_MAIN: &str = "fn main() {\n    println(\"Hello from Peeper!\");\n}\n";

/// Makes the folder `dir` the project `name`: writes its peeper.toml, and its
/// src/main.peep unless that file is there already. Returns whether it wrote
/// src/main.peep. The error is a full message naming the file it is about;
/// an existing peeper.toml is one, and is left as it was, and so is a name
/// that is not a package name or is taken by a library in `libraries`.
pub fn create(dir: &Path, name: &str, libraries: &Path) -> Result<bool, String> {
    let manifest = dir.join(manifest::FILE_NAME);
    if !manifest::is_valid_name(name) {
        return Err(format!("`{name}`: {}", manifest::NAME_RULE));
    }
    if bundled_libraries(libraries)?.contains_key(name) {
        return Err(format!(
            "project name `{name}` is taken by a bundled library"
        ));
    }
    let write_new = |file: &Path, text: &str| {
        std::fs::File::create_new(file).and_then(|mut file| file.write_all(text.as_bytes()))
    };
    write_new(&manifest, &manifest::new_program(name)).map_err(|error| match error.kind() {
        ErrorKind::AlreadyExists => format!("{}: already exists", manifest.display()),
        _ => format!("{}: {error}", manifest.display()),
    })?;
    let source = dir.join(SOURCE_FOLDER);
    std::fs::create_dir_all(&source).map_err(|error| format!("{}: {error}", source.display()))?;
    let main = entry(&source);
    match write_new(&main, NEW_PROJECT_MAIN) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(format!("{}: {error}", main.display())),
    }
}

/// Maps the name of each library in `libraries` to its src folder: each
/// folder in it is a library (`library_packages`). No libraries folder
/// means no bundled libraries.
pub fn bundled_libraries(libraries: &Path) -> Result<HashMap<String, PathBuf>, String> {
    let libraries =
        canonical_path(libraries).map_err(|error| format!("{}: {error}", libraries.display()))?;
    let entries = match std::fs::read_dir(&libraries) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(error) => return Err(format!("{}: {error}", libraries.display())),
    };
    let mut folders = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| format!("{}: {error}", libraries.display()))?;
        // A file beside the libraries, such as a README, is none; a link to
        // a library's folder is one.
        if entry.path().is_dir() {
            folders.push(entry.path());
        }
    }
    library_packages(folders.into_iter().map(|folder| {
        let manifest = manifest::read(&folder);
        (folder, manifest)
    }))
}

/// Maps the name of each bundled library to its src folder, from each
/// library's folder and what its peeper.toml says, read from a disk or
/// from text a page holds. The error is a full message: a folder whose
/// peeper.toml is missing or bad, is no library, or names a library
/// another folder names too would quietly leave out a library every
/// program may need, such as core.
pub fn library_packages(
    libraries: impl IntoIterator<Item = (PathBuf, Result<manifest::Manifest, String>)>,
) -> Result<HashMap<String, PathBuf>, String> {
    let mut found = HashMap::new();
    for (folder, manifest) in libraries {
        let manifest = manifest?;
        let file = folder.join(manifest::FILE_NAME);
        if manifest.build != manifest::Build::Library {
            return Err(manifest::bundled_not_library(&file));
        }
        if let Some(other) = found.insert(manifest.name, folder.join(SOURCE_FOLDER)) {
            let other = other.parent().unwrap_or(&other).display();
            return Err(format!(
                "{}: {other} is a library of this name too",
                file.display()
            ));
        }
    }
    Ok(found)
}

/// How a load may reuse the preceding program of the same project.
pub enum Load<'a> {
    Fresh,
    Reuse(&'a Program),      // trust matching settled stamps for closed files
    VerifyDisk(&'a Program), // read closed files even when their stamps match
}

/// Reads `project`'s entry, or each source file of a library, and every
/// module they import, directly or not. Files
/// are read and parsed by a pool of worker threads, or by this thread on wasm,
/// which cannot start one; only this thread touches the module map, and each
/// module is touched only by its worker until it is handed over.
/// An entry in no package's folder is checked on its own and cannot import.
///
/// `open_files` holds the text of files open in an editor (anything that
/// reads as text, such as a `String`), read instead of what is on disk. Its
/// keys, like `project`'s paths, are spelled as `canonical_path` spells them.
/// Each `.peep` file of a package in it is loaded too, imported or not, so an
/// editor checks the file it has open.
///
/// A file still holding the text it had in the preceding program takes its
/// tree from there instead of being parsed again.
pub fn load(
    project: &Project,
    open_files: &HashMap<PathBuf, impl AsRef<str> + Sync>,
    load: Load<'_>,
) -> Program {
    let (previous, verify_disk) = match load {
        Load::Fresh => (None, false),
        Load::Reuse(previous) => (Some(previous), false),
        Load::VerifyDisk(previous) => (Some(previous), true),
    };
    let with_prelude = file_of(&project.packages, PRELUDE_PATH)
        .is_some_and(|file| file.is_file() || open_files.contains_key(&file));
    let workers = if cfg!(target_family = "wasm") {
        0
    } else {
        std::thread::available_parallelism().map_or(1, |n| n.get())
    };

    let mut starts = Vec::new();
    // Why a library has no files to load.
    let unlisted_library = if let Some(entry) = &project.entry {
        starts.push(entry.clone());
        None
    } else {
        let source = &project.packages[&project.name];
        let listed = add_source_files(source, &mut starts);
        // A page's or an editor's files need no disk.
        let open = (open_files.keys()).any(|file| file.starts_with(source) && is_source_file(file));
        let message = match listed {
            _ if open => None,
            Err(error) => Some(format!("read library: {error}")),
            Ok(()) if starts.is_empty() => {
                Some(format!("no source files in {}", path_text(source)))
            }
            Ok(()) => None,
        };
        message.map(|message| Diagnostic::new(diagnostics::MODULE_NOT_FOUND, message))
    };
    let entry_path =
        (project.entry.as_ref()).map(|entry| import_path_of(&project.packages, entry).0);
    // Each module of the load before, by file, and whether its tree may be
    // taken. A file that gave a diagnostic is parsed again, which gives it
    // again; an unreadable file's has no place, but its tree is not complete.
    let previous_modules: HashMap<&str, (&model::program::Module, bool)> =
        previous.map_or_else(HashMap::new, |previous| {
            let labels = previous
                .diagnostics
                .iter()
                .flat_map(|diagnostic| &diagnostic.labels);
            let reported: HashSet<&str> = (labels.map(|label| match &label.at.owner {
                Owner::File(file) => file.path.as_str(),
                Owner::Declaration(definition) => previous.modules[definition.module.index()]
                    .ast
                    .file
                    .path
                    .as_str(),
            }))
            .collect();
            (previous.modules.iter())
                .map(|module| {
                    let path = module.ast.file.path.as_str();
                    (
                        path,
                        (module, module.ast.complete && !reported.contains(path)),
                    )
                })
                .collect()
        });
    let previous_modules = &previous_modules;
    let mut modules = HashMap::new();
    let (send_job, jobs) = mpsc::channel::<Job>();
    let jobs = Mutex::new(jobs);
    let (send_module, done) = mpsc::channel();
    std::thread::scope(|scope| {
        let start_worker = || {
            let send_module = send_module.clone();
            let jobs = &jobs;
            scope.spawn(move || {
                loop {
                    // The lock is held only while taking a job.
                    let job = jobs
                        .lock()
                        .expect("a worker never panics holding the lock")
                        .recv();
                    let Ok(job) = job else { break }; // no more jobs
                    // A panic goes to the main thread, which would
                    // otherwise wait for this module forever.
                    let loaded = std::panic::catch_unwind(AssertUnwindSafe(|| {
                        load_module(
                            &project.packages,
                            open_files,
                            job,
                            with_prelude,
                            verify_disk,
                        )
                    }));
                    _ = send_module.send(loaded);
                }
            });
        };
        // One worker starts for each job given out, up to `workers`, so a
        // load that reads few files starts few threads.
        let mut started = 0;

        let mut seen = HashSet::new();
        // The jobs found and not yet given out.
        let mut found = Vec::new();
        for file in starts {
            let (path, in_package) = import_path_of(&project.packages, &file);
            if seen.insert(path.clone()) {
                found.push(Job::new(
                    path,
                    file,
                    !in_package,
                    open_files,
                    previous_modules,
                ));
            }
        }
        // A module of the project that an editor has open is checked even
        // when no import reaches it from the entry.
        for file in open_files.keys().filter(|file| is_source_file(file)) {
            let (path, in_package) = import_path_of(&project.packages, file);
            if in_package && seen.insert(path.clone()) {
                found.push(Job::new(
                    path,
                    file.clone(),
                    false,
                    open_files,
                    previous_modules,
                ));
            }
        }
        // The jobs done on this thread: with no workers, every one; else a
        // module whose file is as it was, which is not read, so loading it
        // costs less than handing it to a worker and back.
        let mut here = Vec::new();
        // Each path enters `seen` once, and `modules` when it is loaded.
        loop {
            for job in found.drain(..) {
                if workers == 0 || job.same_on_disk(verify_disk).is_some() {
                    here.push(job);
                } else {
                    _ = send_job.send(job);
                    if started < workers {
                        started += 1;
                        start_worker();
                    }
                }
            }
            if modules.len() == seen.len() {
                break;
            }
            let loaded = if let Some(job) = here.pop() {
                load_module(
                    &project.packages,
                    open_files,
                    job,
                    with_prelude,
                    verify_disk,
                )
            } else {
                // This thread holds `send_module`, so a receive always ends.
                let loaded = done.recv().expect("this thread holds a sender");
                // Unwinding drops `send_job`, which ends the other workers.
                loaded.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            };
            for (_, path) in &loaded.imports {
                if seen.insert(path.clone()) {
                    let file =
                        file_of(&project.packages, path).expect("an import's package is known");
                    found.push(Job::new(
                        path.clone(),
                        file,
                        false,
                        open_files,
                        previous_modules,
                    ));
                }
            }
            modules.insert(loaded.path.clone(), loaded);
        }
        drop(send_job); // ends the workers
    });

    let (order, cycles) = sort_modules(&modules);
    // Each path keeps the id the load before gave it, so results kept by id
    // still name it; a new path takes the next id, in the program's order.
    let kept = previous.iter().flat_map(|previous| &previous.modules);
    let mut ids: HashMap<String, ModuleId> = (kept.enumerate())
        .map(|(index, module)| (module.path.clone(), ModuleId::from_index(index)))
        .collect();
    for path in &order {
        let next = ModuleId::from_index(ids.len());
        ids.entry(path.clone()).or_insert(next);
    }
    let mut diagnostics = cycles;
    diagnostics.extend(unlisted_library);
    let mut checkable = !diagnostics.iter().any(Diagnostic::is_error);
    let mut by_id: Vec<Option<model::program::Module>> = ids.values().map(|_| None).collect();
    // The order holds every module: the sort visits each.
    for path in &order {
        let mut loaded = modules
            .remove(path)
            .expect("the order holds each loaded module once");
        checkable &= loaded.imports_complete;
        diagnostics.append(&mut loaded.diagnostics);
        by_id[ids[path].index()] = Some(loaded.into_module(&ids));
    }
    // A module the load before had and this one did not reach keeps its id.
    let modules = (by_id.into_iter().enumerate())
        .map(|(index, module)| {
            module.unwrap_or_else(|| {
                let previous = previous.expect("an id this load did not give is the load before's");
                previous.modules[index].clone()
            })
        })
        .collect();
    Program {
        modules,
        order: order.iter().map(|path| ids[path]).collect(),
        diagnostics,
        checkable,
        root: project.root.clone(),
        entry: entry_path.and_then(|path| ids.get(&path).copied()),
    }
}

/// Adds each source file in `folder` and the folders in it to `files`. The
/// error names the folder that could not be read.
fn add_source_files(folder: &Path, files: &mut Vec<PathBuf>) -> Result<(), String> {
    let unread = |error: std::io::Error| format!("{}: {error}", path_text(folder));
    // A link to a folder is not followed: one back up would load the same
    // files again on each way round.
    for entry in std::fs::read_dir(folder).map_err(unread)? {
        let entry = entry.map_err(unread)?;
        let path = entry.path();
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            add_source_files(&path, files)?;
        } else if is_source_file(&path) {
            files.push(path);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
