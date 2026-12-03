//! `fvm images`, `fvm pull`, `fvm rmi`.

use std::process::ExitCode;

use fvm_core::paths::Paths;
use fvm_core::resources::ByteSize;
use fvm_image::library::LIBRARY;
use fvm_image::{ImageInfo, ImageStore, PullEvent};
use serde::Serialize;

use crate::cli::{ImageArg, ImagesArgs, ImagesListArgs};
use crate::error::CliError;
use crate::output;

#[derive(Serialize)]
struct ImageView {
    name: String,
    reference: Option<String>,
    digest: Option<String>,
    size_bytes: u64,
}

impl From<&ImageInfo> for ImageView {
    fn from(image: &ImageInfo) -> Self {
        Self {
            name: image.name.clone(),
            reference: image.reference.clone(),
            digest: image.digest.clone(),
            size_bytes: image.size_bytes,
        }
    }
}

pub(crate) fn list(args: &ImagesListArgs, json: bool) -> Result<ExitCode, CliError> {
    if args.library {
        return library(json);
    }
    let images = store()?.list();
    if json {
        let views: Vec<ImageView> = images.iter().map(ImageView::from).collect();
        output::json(&views)?;
        return Ok(ExitCode::SUCCESS);
    }
    if images.is_empty() {
        eprintln!("No local images. Get one with `fvm pull alpine`.");
        return Ok(ExitCode::SUCCESS);
    }
    let rows: Vec<Vec<String>> = images
        .iter()
        .map(|image| {
            vec![
                image.name.clone(),
                ByteSize::from_bytes(image.size_bytes).human(),
                image
                    .digest
                    .as_deref()
                    .map_or_else(|| "local build".to_owned(), short_digest),
            ]
        })
        .collect();
    output::table(&["NAME", "SIZE", "DIGEST"], &rows);
    Ok(ExitCode::SUCCESS)
}

#[derive(Serialize)]
struct LibraryView {
    name: &'static str,
    reference: &'static str,
    about: &'static str,
    pulled: bool,
}

/// The distributions fvm offers, and which are already here.
fn library(json: bool) -> Result<ExitCode, CliError> {
    let store = store()?;
    let views: Vec<LibraryView> = LIBRARY
        .iter()
        .map(|image| LibraryView {
            name: image.name,
            reference: image.reference,
            about: image.about,
            pulled: store.resolve(image.name).is_some(),
        })
        .collect();
    if json {
        output::json(&views)?;
        return Ok(ExitCode::SUCCESS);
    }
    let rows: Vec<Vec<String>> = views
        .iter()
        .map(|view| {
            let pulled = if view.pulled { "yes" } else { "" };
            vec![
                view.name.to_owned(),
                pulled.to_owned(),
                view.about.to_owned(),
            ]
        })
        .collect();
    output::table(&["NAME", "PULLED", "ABOUT"], &rows);
    Ok(ExitCode::SUCCESS)
}

pub(crate) async fn pull(args: ImageArg, json: bool) -> Result<ExitCode, CliError> {
    let image = pull_image(&store()?, &args.image, !json).await?;
    if json {
        output::json(&ImageView::from(&image))?;
    }
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn remove(args: ImagesArgs, json: bool) -> Result<ExitCode, CliError> {
    let store = store()?;
    for image in &args.images {
        store.remove(image)?;
        if !json {
            println!("{image}");
        }
    }
    if json {
        output::json(&args.images)?;
    }
    Ok(ExitCode::SUCCESS)
}

/// Pulls `name` unless a local image already answers to it.
pub(crate) async fn ensure(name: &str, show_progress: bool) -> Result<(), CliError> {
    let store = store()?;
    if store.resolve(name).is_none() {
        pull_image(&store, name, show_progress).await?;
    }
    Ok(())
}

async fn pull_image(
    store: &ImageStore,
    name: &str,
    show_progress: bool,
) -> Result<ImageInfo, CliError> {
    if show_progress && let Some((source, prefix)) = crate::sources::origin(name) {
        eprintln!(
            "{name} comes from source `{source}` ({prefix}); fvm does not vet community images"
        );
    }
    let progress = progress_printer(show_progress);
    let image = store.pull(name, &progress).await?;
    if show_progress {
        eprintln!(
            "Pulled {} ({})",
            image.name,
            ByteSize::from_bytes(image.size_bytes).human()
        );
    }
    Ok(image)
}

/// Prints pull and disk-building progress to stderr, when `show`.
pub(crate) fn progress_printer(show: bool) -> impl Fn(PullEvent) + Send + Sync {
    move |event: PullEvent| {
        if !show {
            return;
        }
        match event {
            PullEvent::Resolved {
                reference,
                layers,
                bytes,
                ..
            } => eprintln!(
                "Pulling {reference} ({layers} layers, {})",
                ByteSize::from_bytes(bytes).human()
            ),
            PullEvent::AlreadyBuilt => eprintln!("  disk already built"),
            PullEvent::Layer {
                index,
                total,
                bytes,
                cached,
            } => eprintln!(
                "  layer {index}/{total}  {}{}",
                ByteSize::from_bytes(bytes).human(),
                if cached { "  (cached)" } else { "" }
            ),
            PullEvent::Flattening => eprintln!("  merging layers"),
            PullEvent::Formatting => eprintln!("  building the disk"),
            _ => {}
        }
    }
}

fn store() -> Result<ImageStore, CliError> {
    Ok(ImageStore::new(&Paths::discover()?))
}

/// `sha256:abcdef123456...` → `abcdef123456`.
fn short_digest(digest: &str) -> String {
    digest
        .trim_start_matches("sha256:")
        .chars()
        .take(12)
        .collect()
}

#[derive(serde::Serialize)]
struct SearchView {
    name: String,
    description: String,
    stars: u64,
    official: bool,
    library: bool,
}

pub(crate) async fn search(args: crate::cli::SearchArgs, json: bool) -> Result<ExitCode, CliError> {
    let results = fvm_image::search(&args.query, args.limit).await?;
    if json {
        let views: Vec<SearchView> = results
            .into_iter()
            .map(|r| SearchView {
                name: r.name,
                description: r.description,
                stars: r.stars,
                official: r.official,
                library: r.library,
            })
            .collect();
        output::json(&views)?;
        return Ok(ExitCode::SUCCESS);
    }
    let rows: Vec<Vec<String>> = results
        .iter()
        .map(|r| {
            let mark = if r.library {
                "library"
            } else if r.official {
                "official"
            } else {
                ""
            };
            let mut description: String = r.description.chars().take(60).collect();
            if r.description.chars().count() > 60 {
                description.push('…');
            }
            vec![
                r.name.clone(),
                if r.library {
                    "-".to_owned()
                } else {
                    r.stars.to_string()
                },
                mark.to_owned(),
                description,
            ]
        })
        .collect();
    output::table(&["NAME", "STARS", "", "DESCRIPTION"], &rows);
    Ok(ExitCode::SUCCESS)
}
