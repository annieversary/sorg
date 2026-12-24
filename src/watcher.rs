use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::mpsc::{channel, Receiver},
    time::Duration,
};

use color_eyre::{eyre::Context, Result};
use notify_debouncer_mini::{
    new_debouncer,
    notify::{RecommendedWatcher, RecursiveMode},
    DebounceEventResult, Debouncer,
};

/// Waits for changes to a set of files, or to anything inside a set of folders
pub struct SiteWatcher {
    debouncer: Debouncer<RecommendedWatcher>,
    events: Receiver<DebounceEventResult>,
    folders: Vec<PathBuf>,
    files: HashSet<PathBuf>,
    watched_parents: HashSet<PathBuf>,
}

impl SiteWatcher {
    pub fn new(folders: &[&Path]) -> Result<Self> {
        let (tx, events) = channel();
        let mut debouncer = new_debouncer(Duration::from_millis(100), tx)?;

        // events have canonical paths
        let folders = folders
            .iter()
            .map(|folder| {
                let folder = folder
                    .canonicalize()
                    .with_context(|| format!("could not find {}", folder.display()))?;
                debouncer
                    .watcher()
                    .watch(&folder, RecursiveMode::Recursive)?;
                Ok(folder)
            })
            .collect::<Result<_>>()?;

        Ok(Self {
            debouncer,
            events,
            folders,
            files: HashSet::new(),
            watched_parents: HashSet::new(),
        })
    }

    /// Files don't have to exist yet. Their parent folder is what gets watched, so files that
    /// are created later or replaced on save are still noticed.
    pub fn track_file(&mut self, path: &Path) {
        let in_place = parent(path)
            .canonicalize()
            .ok()
            .zip(path.file_name())
            .map(|(parent, name)| parent.join(name));
        // differs from `in_place` for symlinks
        let target = path.canonicalize().ok();

        for file in [in_place, target].into_iter().flatten() {
            let folder = parent(&file).to_path_buf();
            let covered = self.watched_parents.contains(&folder)
                || self.folders.iter().any(|f| folder.starts_with(f));
            if !covered {
                match self
                    .debouncer
                    .watcher()
                    .watch(&folder, RecursiveMode::NonRecursive)
                {
                    Ok(()) => {
                        self.watched_parents.insert(folder);
                    }
                    Err(e) => println!("Warning: could not watch {}: {e}", folder.display()),
                }
            }
            self.files.insert(file);
        }
    }

    /// Blocks until something relevant changes. Returns false if watching stopped.
    pub fn wait_for_change(&self) -> bool {
        while let Ok(result) = self.events.recv() {
            match result {
                Ok(events) if events.iter().any(|e| self.is_relevant(&e.path)) => return true,
                Ok(_) => {}
                Err(e) => println!("watch error: {e:?}"),
            }
        }
        false
    }

    fn is_relevant(&self, path: &Path) -> bool {
        self.files.contains(path) || self.folders.iter().any(|f| path.starts_with(f))
    }
}

fn parent(path: &Path) -> &Path {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    }
}
