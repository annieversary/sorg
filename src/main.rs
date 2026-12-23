use ::tera::Tera;
use color_eyre::{
    eyre::{eyre, Context},
    Result,
};
use filetime::FileTime;
use folders::generate_folders;
use macros::Macros;
use notify_debouncer_mini::{new_debouncer, notify::*};
use orgize::{Org, ParseConfig};
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    rc::Rc,
    sync::mpsc,
    time::Duration,
};
use vfs::{PhysicalFS, VfsPath};

mod args;
mod config;
mod context;
mod count_words;
mod folders;
mod footnotes;
mod helpers;
mod hotreloading;
mod macros;
mod page;
mod render;
mod rss;
mod snapshot;
mod tera;

use crate::tera::make_tera;
use args::{Args, SorgMode};
use config::{Config, TODO_KEYWORDS};
use page::*;

fn main() -> Result<()> {
    color_eyre::install()?;

    let args = Args::from_env()?;

    let fs: VfsPath = PhysicalFS::new(args.root_folder()).into();

    if !args.path.is_file() {
        return Err(eyre!("Provided path is not a file"));
    }

    let source = fs
        .join(args.file_name()?)?
        .read_to_string()
        .with_context(|| "Failed to read file")?;

    let org = Org::parse_custom(
        &source,
        &ParseConfig {
            todo_keywords: TODO_KEYWORDS.to_org_config(),
        },
    );
    let config = Config::new(&fs, &args, &org)?;
    let tera = make_tera(&config)?;

    match args.mode {
        SorgMode::Run => {
            build_files(&config, &source, org, tera)?;
        }
        SorgMode::Serve => {
            build_files(&config, &source, org, tera)?;

            let server = file_serve::Server::new(&config.build_folder);
            println!("Serving at http://{}", server.addr());

            server.serve().unwrap();
        }
        SorgMode::Watch => {
            let initial_org_files = build_files(&config, &source, org, tera)?;

            let (_ws_thread, ws_tx) = hotreloading::init_websockets();

            let (path_tx, path_rx) = mpsc::channel::<Vec<PathBuf>>();

            let a = args.clone();
            let mut watcher = new_debouncer(Duration::from_millis(100), move |res| match res {
                Ok(_event) => {
                    fn cycle(fs: &VfsPath, args: &Args) -> Result<Vec<PathBuf>> {
                        let source = fs
                            .join(args.file_name()?)?
                            .read_to_string()
                            .with_context(|| "Failed to read file")?;

                        let org = Org::parse_custom(
                            &source,
                            &ParseConfig {
                                todo_keywords: TODO_KEYWORDS.to_org_config(),
                            },
                        );
                        let config = Config::new(fs, args, &org)?;
                        let tera = make_tera(&config)?;

                        build_files(&config, &source, org, tera)
                    }
                    match cycle(&fs, &a) {
                        Err(err) => println!("Error occurred: {err}"),
                        Ok(new_paths) => {
                            let _ = path_tx.send(new_paths);
                            ws_tx.send(()).unwrap();
                        }
                    }
                }
                Err(e) => println!("watch error: {:?}", e),
            })?;

            watcher
                .watcher()
                .watch(Path::new(&args.path), RecursiveMode::NonRecursive)?;
            watcher
                .watcher()
                .watch(&config.templates_folder, RecursiveMode::Recursive)?;
            let root = args.root_folder();
            for path in &initial_org_files {
                let abs = root.join(path);
                if let Err(e) = watcher.watcher().watch(&abs, RecursiveMode::NonRecursive) {
                    println!("Warning: could not watch {}: {e}", abs.display());
                }
            }

            std::thread::spawn(move || {
                let root = args.root_folder();
                let mut watched: HashSet<PathBuf> = initial_org_files
                    .into_iter()
                    .map(|p| root.join(p))
                    .collect();
                while let Ok(new_paths) = path_rx.recv() {
                    for path in new_paths {
                        let abs = root.join(&path);
                        if !watched.contains(&abs) {
                            if let Err(e) =
                                watcher.watcher().watch(&abs, RecursiveMode::NonRecursive)
                            {
                                println!("Warning: could not watch {}: {e}", abs.display());
                            }
                            watched.insert(abs);
                        }
                    }
                }
            });

            let server = file_serve::Server::new(&config.build_folder);
            println!("Serving at http://{}", server.addr());

            server.serve().unwrap();
        }
        SorgMode::Folders { generate_gitignore } => {
            generate_folders(config.static_path, org, generate_gitignore)?
        }
        SorgMode::Snapshot { url, force } => snapshot::run(&config.static_folder, &url, force)?,
    }

    Ok(())
}

fn build_files(
    config: &Config,
    source: &str,
    org: Org<'_>,
    mut tera: Tera,
) -> Result<Vec<std::path::PathBuf>> {
    let macros = Macros::parse(source, config.root_path.clone())?;

    let tree = Page::parse_index(
        &org,
        org.document().first_child(&org).unwrap(),
        &TODO_KEYWORDS,
        "".to_string(),
        0,
        config.release,
    );

    let org_file_paths = tree.collect_org_file_paths();

    if config.build_path.exists()? {
        config
            .build_path
            .remove_dir_all()
            .with_context(|| "Couldn't clear build directory")?;
    }

    copy_dir_preserve_times(&config.static_folder, &config.build_folder)
        .with_context(|| "Failed to copy static folder into build folder")?;

    tera.register_function("get_pages", tera::make_get_pages(&tree));
    tree.render(
        &tera,
        config.build_path.clone(),
        config,
        &org,
        Rc::new(macros),
        config.hotreloading,
    )?;

    if config.verbose {
        println!("done");
    }

    Ok(org_file_paths)
}

fn copy_dir_preserve_times(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if src_path.is_dir() {
            copy_dir_preserve_times(&src_path, &dst_path)?;
        } else {
            fs::copy(&src_path, &dst_path)?;
            let meta = fs::metadata(&src_path)?;
            filetime::set_file_times(
                &dst_path,
                FileTime::from_last_access_time(&meta),
                FileTime::from_last_modification_time(&meta),
            )?;
        }
    }
    Ok(())
}
