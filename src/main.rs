use ::tera::Tera;
use color_eyre::{
    eyre::{bail, eyre, Context},
    Result,
};
use filetime::FileTime;
use folders::generate_folders;
use macros::Macros;
use orgize::{Org, ParseConfig};
use std::{
    fs,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, TcpListener},
    panic::{catch_unwind, AssertUnwindSafe},
    path::{Path, PathBuf},
    rc::Rc,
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
mod watcher;

use crate::tera::make_tera;
use args::{Args, SorgMode};
use config::{Config, TODO_KEYWORDS};
use hotreloading::{PageReload, ReloadServer};
use page::*;
use watcher::SiteWatcher;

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
    let mut config = Config::new(&fs, &args, &org)?;
    let tera = make_tera(&config)?;

    match args.mode {
        SorgMode::Run => {
            build_files(&config, &source, &org, tera, &mut vec![])?;
        }
        SorgMode::Serve => {
            let server = make_server(&config.build_folder);
            config.url = format!("http://{}", server.addr());
            build_files(&config, &source, &org, tera, &mut vec![])?;

            println!("Serving at http://{}", server.addr());
            server.serve().unwrap();
        }
        SorgMode::Watch => {
            let server = make_server(&config.build_folder);
            let url = format!("http://{}", server.addr());

            let mut watcher = SiteWatcher::new(&[&config.templates_folder, &config.static_folder])?;
            watcher.track_file(&args.path);

            let reload_server = ReloadServer::start()?;
            let page_reload = reload_server.next_build();
            config.url = url.clone();
            config.hotreloading = Some(page_reload);

            let mut dependencies = vec![];
            build_files(&config, &source, &org, tera, &mut dependencies)?;
            reload_server.publish(page_reload);

            std::thread::spawn(move || loop {
                for path in dependencies.drain(..) {
                    watcher.track_file(&path);
                }
                if !watcher.wait_for_change() {
                    break;
                }

                let page_reload = reload_server.next_build();
                // a panic in a dependency shouldn't stop later saves from being built
                let result = catch_unwind(AssertUnwindSafe(|| {
                    rebuild(&fs, &args, &url, page_reload, &mut dependencies)
                }));
                match result {
                    Ok(Ok(())) => reload_server.publish(page_reload),
                    Ok(Err(err)) => println!("Error occurred: {err:#}"),
                    Err(_) => println!("Error occurred: the build panicked"),
                }
            });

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

/// Picks a port that's free on every address `localhost` can resolve to. `file_serve` settles for
/// one of them, which lets two servers end up sharing a url.
fn make_server(folder: &Path) -> file_serve::Server {
    let is_free = |port: &u16| {
        [
            IpAddr::from(Ipv4Addr::LOCALHOST),
            IpAddr::from(Ipv6Addr::LOCALHOST),
        ]
        .into_iter()
        .all(|ip| match TcpListener::bind((ip, *port)) {
            Ok(_) => true,
            Err(e) => e.kind() != std::io::ErrorKind::AddrInUse,
        })
    };

    let mut builder = file_serve::ServerBuilder::new(folder);
    if let Some(port) = (1024..9000).find(is_free) {
        builder.port(port);
    }
    builder.build()
}

fn rebuild(
    fs: &VfsPath,
    args: &Args,
    url: &str,
    page_reload: PageReload,
    dependencies: &mut Vec<PathBuf>,
) -> Result<()> {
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
    let mut config = Config::new(fs, args, &org)?;
    config.url = url.to_string();
    config.hotreloading = Some(page_reload);
    let tera = make_tera(&config)?;

    build_files(&config, &source, &org, tera, dependencies)
}

/// Builds the site next to the build folder and swaps it in once it's complete, so a failed
/// build leaves the previous one in place.
///
/// Files the pages were built from are added to `dependencies`, even if the build fails.
fn build_files(
    config: &Config,
    source: &str,
    org: &Org<'_>,
    tera: Tera,
    dependencies: &mut Vec<PathBuf>,
) -> Result<()> {
    check_build_folder(config)?;

    let build_name = config.build_path.filename();
    let new_name = format!(".{build_name}.new");
    let new_folder = config.build_folder.with_file_name(&new_name);
    let old_folder = config
        .build_folder
        .with_file_name(format!(".{build_name}.old"));

    remove_dir_if_exists(&new_folder)?;
    let result = render_site(
        config,
        source,
        org,
        tera,
        dependencies,
        &new_folder,
        config.build_path.parent().join(new_name)?,
    );
    if let Err(err) = result {
        let _ = remove_dir_if_exists(&new_folder);
        return Err(err);
    }

    remove_dir_if_exists(&old_folder)?;
    if config.build_folder.exists() {
        fs::rename(&config.build_folder, &old_folder)
            .with_context(|| "Couldn't move the previous build away")?;
    }
    fs::rename(&new_folder, &config.build_folder)
        .with_context(|| "Couldn't move the new build into place")?;
    remove_dir_if_exists(&old_folder)?;

    if config.verbose {
        println!("done");
    }

    Ok(())
}

fn render_site(
    config: &Config,
    source: &str,
    org: &Org<'_>,
    mut tera: Tera,
    dependencies: &mut Vec<PathBuf>,
    out_folder: &Path,
    out_path: VfsPath,
) -> Result<()> {
    let macros = Rc::new(Macros::parse(source, config.root_path.clone())?);

    let tree = Page::parse_index(
        org,
        org.document()
            .first_child(org)
            .ok_or_else(|| eyre!("The org file has no headings"))?,
        &TODO_KEYWORDS,
        "".to_string(),
        0,
        config.release,
    );
    dependencies.extend(
        tree.collect_org_file_paths()
            .iter()
            .map(|path| config.root_folder.join(path)),
    );

    copy_dir_preserve_times(&config.static_folder, out_folder)
        .with_context(|| "Failed to copy static folder into build folder")?;

    tera.register_function("get_pages", tera::make_get_pages(&tree));
    let result = tree.render(
        &tera,
        out_path,
        config,
        org,
        macros.clone(),
        config.hotreloading,
    );
    dependencies.extend(
        macros
            .loaded_files()
            .iter()
            .map(|path| config.root_folder.join(path)),
    );
    result.map(|_| ())
}

/// The build folder gets replaced, so it can't be one that holds the site's sources
fn check_build_folder(config: &Config) -> Result<()> {
    let canonicalize = |path: &Path| {
        if path.as_os_str().is_empty() {
            Path::new(".").canonicalize()
        } else {
            path.canonicalize()
        }
    };
    let Ok(build) = canonicalize(&config.build_folder) else {
        return Ok(());
    };
    for folder in [
        &config.root_folder,
        &config.static_folder,
        &config.templates_folder,
    ] {
        if canonicalize(folder).is_ok_and(|folder| folder.starts_with(&build)) {
            bail!(
                "the build folder {} contains the site's sources, set #+build to another folder",
                build.display()
            );
        }
    }
    Ok(())
}

fn remove_dir_if_exists(path: &Path) -> Result<()> {
    match fs::remove_dir_all(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("Couldn't remove {}", path.display()))
        }
        _ => Ok(()),
    }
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
