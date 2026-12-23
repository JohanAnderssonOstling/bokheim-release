#[cfg(feature = "builder")]
use metadata_server::import_collections;
use metadata_server::{MetadataService, WorkLookup, app};
#[cfg(feature = "builder")]
use metadata_server::{import_authorities, import_description_snapshot, import_edition_descriptions, import_snapshot_with_series, import_subject_editions, index_authorities, index_work_editions, index_work_search};
use std::{
    io,
    net::SocketAddr,
    path::{Path, PathBuf},
};
use subject_projection::installed;
use tracing_subscriber::{EnvFilter, fmt};
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    fmt().with_writer(io::stderr).with_env_filter(EnvFilter::from_default_env()).init();
    if let Some(path) = std::env::var_os("BOKHEIM_RUNTIME_TAXONOMY").map(PathBuf::from) {
        installed::validate(&path, installed::metadata(&path)?)?;
        installed::activate(&path)?;
    }
    let mut args = std::env::args_os().skip(1).collect::<Vec<_>>();
    let output = if let Some(index) = args.iter().position(|arg| arg == "--output") {
        if args.first().and_then(|arg| arg.to_str()) != Some("import-collections") || index + 1 >= args.len() {
            return Err(usage().into());
        }
        let path = PathBuf::from(args.remove(index + 1));
        args.remove(index);
        Some(path)
    } else {
        None
    };
    let series = if let Some(index) = args.iter().position(|arg| arg == "--series") {
        if !matches!(args.first().and_then(|arg| arg.to_str()), Some("import" | "import-collections" | "import-subject-editions")) || index + 1 >= args.len() {
            return Err(usage().into());
        }
        let path = PathBuf::from(args.remove(index + 1));
        args.remove(index);
        Some(path)
    } else {
        None
    };
    let command = args.first().and_then(|a| a.to_str()).ok_or_else(usage)?;
    let providers = std::env::var_os("BOKHEIM_METADATA_PROVIDERS").map(PathBuf::from);
    let descriptions = std::env::var_os("BOKHEIM_METADATA_DESCRIPTION_DATABASE").map(PathBuf::from);
    match command {
        #[cfg(feature = "builder")]
        "import-collections" if (4..=5).contains(&args.len()) => {
            let limit = args.get(4).map(|value| value.to_string_lossy().parse::<usize>()).transpose()?;
            println!("{}", import_collections(Path::new(&args[1]), Path::new(&args[2]), series.as_deref(), Path::new(&args[3]), limit, output.as_deref())?);
        }
        #[cfg(feature = "builder")]
        "import-edition-descriptions" if (3..=4).contains(&args.len()) => {
            let limit = args.get(3).map(|value| value.to_string_lossy().parse::<usize>()).transpose()?;
            println!("{}", import_edition_descriptions(Path::new(&args[1]), Path::new(&args[2]), limit)?);
        }
        #[cfg(feature = "builder")]
        "index-work-search" if args.len() == 2 => {
            println!("{}", index_work_search(Path::new(&args[1]))?);
        }
        #[cfg(feature = "builder")]
        "index-work-editions" if args.len() == 2 => {
            println!("{}", index_work_editions(Path::new(&args[1]))?);
        }
        "lookup-works" if args.len() == 3 => {
            let request: metadata_contract::works::WorkLookupRequest = serde_json::from_slice(&std::fs::read(&args[2])?)?;
            let index = WorkLookup::open(Path::new(&args[1]))?;
            println!("{}", serde_json::to_string(&metadata_contract::works::WorkLookupResponse { results: index.resolve(request.queries)? })?);
        }
        #[cfg(feature = "builder")]
        "index-authorities" if args.len() == 2 => {
            println!("{}", index_authorities(Path::new(&args[1]))?);
        }
        #[cfg(feature = "builder")]
        "import-subject-editions" if (5..=6).contains(&args.len()) => {
            let limit = args.get(5).map(|value| value.to_string_lossy().parse::<usize>()).transpose()?;
            import_subject_editions(Path::new(&args[1]), Path::new(&args[2]), Path::new(&args[3]), Path::new(&args[4]), limit, series.as_deref())?;
        }
        "evaluate-subjects" if args.len() == 3 => {
            let request: metadata_contract::books::BookEnrichmentRequest = serde_json::from_slice(&std::fs::read(&args[2])?)?;
            let service = MetadataService::open_with_supplements(Path::new(&args[1]), &required_path("BOKHEIM_METADATA_DEMAND")?, providers.as_deref(), descriptions.as_deref())?;
            println!("{}", serde_json::to_string(&service.evaluate_subjects(request.books).await?)?);
        }
        #[cfg(feature = "builder")]
        "import" if args.len() == 5 && args[1] == "authorities" => {
            import_authorities(Path::new(&args[2]), Path::new(&args[3]), Path::new(&args[4]))?;
        }
        #[cfg(feature = "builder")]
        "import" if !args.get(1).is_some_and(|a| a == "descriptions") && (5..=6).contains(&args.len()) => {
            let limit = args.get(5).map(|a| a.to_string_lossy().parse::<usize>()).transpose()?;
            import_snapshot_with_series(Path::new(&args[1]), Path::new(&args[2]), Path::new(&args[3]), Path::new(&args[4]), limit, series.as_deref())?;
        }
        #[cfg(feature = "builder")]
        "import" if args.get(1).is_some_and(|a| a == "descriptions") && (5..=6).contains(&args.len()) => {
            let limit = args.get(5).map(|a| a.to_string_lossy().parse::<usize>()).transpose()?;
            import_description_snapshot(Path::new(&args[2]), Path::new(&args[3]), &args[4].to_string_lossy(), limit)?;
        }
        "serve" if args.len() == 1 => {
            let source = required_path("BOKHEIM_METADATA_WORKS")?;
            let cache = required_path("BOKHEIM_METADATA_DEMAND")?;
            let bind: SocketAddr = std::env::var("BOKHEIM_METADATA_BIND").unwrap_or_else(|_| "127.0.0.1:8091".into()).parse()?;
            if !bind.ip().is_loopback() && std::env::var("BOKHEIM_METADATA_ALLOW_PUBLIC_HTTP").as_deref() != Ok("true") {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, "non-loopback plain HTTP requires BOKHEIM_METADATA_ALLOW_PUBLIC_HTTP=true; use a TLS reverse proxy in production").into());
            }
            let service = MetadataService::open_with_supplements(&source, &cache, providers.as_deref(), descriptions.as_deref())?;
            let listener = tokio::net::TcpListener::bind(bind).await?;
            axum::serve(listener, app(service)).with_graceful_shutdown(shutdown_signal()).await?;
        }
        _ => return Err(usage().into()),
    }
    Ok(())
}
fn required_path(name: &str) -> Result<PathBuf, io::Error> {
    std::env::var_os(name).map(PathBuf::from).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, format!("{name} is required")))
}
fn usage() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "usage: metadata-server serve\n       metadata-server evaluate-subjects SOURCE.sqlite REQUEST.json\n       metadata-server lookup-works SOURCE.sqlite REQUEST.json\n       metadata-server index-work-search SOURCE.sqlite\n       metadata-server index-work-editions SOURCE.sqlite\n       metadata-server index-authorities SOURCE.sqlite\n       metadata-server import EDITIONS.gz WORKS.gz AUTHORS.gz OUT.sqlite [MAX_RECORDS] [--series OTHER.gz]\n       metadata-server import authorities SOURCE.sqlite EVIDENCE.sqlite OUT.sqlite\n       metadata-server import descriptions WORKS.gz OUT.sqlite DUMP_DATE [MAX_RECORDS]\n       metadata-server import-collections EDITIONS.gz WORKS.gz SOURCE.sqlite [MAX_RECORDS] [--series OTHER.gz] [--output INDEX.sqlite3]\n       metadata-server import-edition-descriptions EDITIONS.gz SOURCE.sqlite [MAX_RECORDS]\n       metadata-server import-subject-editions EDITIONS.gz WORKS.gz AUTHORS.gz OUT.sqlite [MAX_RECORDS] [--series OTHER.gz]",
    )
}
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            s.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {_=ctrl_c=>{},_=terminate=>{}}
}
