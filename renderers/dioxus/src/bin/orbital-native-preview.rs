//! Desktop preview for the dioxus-native (Blitz) render path.
//!
//! Usage:
//!   orbital-native-preview <schema.orb> [--css <file.css>]... [--theme NAME] [--server URL] [--sign-in-site URL] [--events A,B,C] [--navigate PATH]... [--event NAME PAYLOAD_JSON]... [--capture-gpu PNG WIDTH HEIGHT] [--capture-scale DPR]
//!
//! Resolves the schema with `orb resolve` (the pipeline `orb verify` runs),
//! seeds singleton entities, opens a Blitz window, and optionally fires a
//! comma-separated event list after mount (for scripted checks). By default
//! it uses the synced web client CSS and the native compatibility layer;
//! `--css` overrides that stack.
//!
//! The bin is desktop-only: on wasm32 the crate's `native` module is cfg'd
//! out (the browser glue lives in `src/wasm.rs`), so a stub `main` keeps
//! `cargo build --target wasm32-unknown-unknown` (which builds all targets of
//! the package) from failing on the missing module.

#[cfg(not(target_arch = "wasm32"))]
fn main() {
    // Log level from RUST_LOG (default info) — canvas/mutation forensics need
    // `RUST_LOG="dioxus_native_dom=trace,blitz_dom=debug"`.
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_target(true)
        .with_env_filter(filter)
        .init();

    let mut schema_path: Option<String> = None;
    let mut css_paths: Vec<String> = Vec::new();
    let mut events: Vec<(String, String)> = Vec::new();
    let mut paths: Vec<String> = Vec::new();
    let mut gpu_capture: Option<(String, u32, u32)> = None;
    let mut capture_scale: f32 = 1.0;
    let mut export_client: Option<String> = None;
    let mut theme: Option<String> = None;
    #[cfg(feature = "native-http")]
    let mut server_url: Option<String> = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--css" => {
                let Some(p) = args.next() else {
                    eprintln!("--css requires a path");
                    std::process::exit(2);
                };
                css_paths.push(p);
            }
            "--events" => {
                let Some(e) = args.next() else {
                    eprintln!("--events requires a comma-separated list");
                    std::process::exit(2);
                };
                events.extend(
                    e.split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|name| (name.to_string(), String::new())),
                );
            }
            "--navigate" => {
                let Some(path) = args.next() else {
                    eprintln!("--navigate requires a path");
                    std::process::exit(2);
                };
                paths.push(path);
            }
            "--event" => {
                let (Some(name), Some(payload)) = (args.next(), args.next()) else {
                    eprintln!("--event requires a name and JSON payload");
                    std::process::exit(2);
                };
                events.push((name, payload));
            }
            "--capture-gpu" => {
                let (Some(path), Some(width), Some(height)) =
                    (args.next(), args.next(), args.next())
                else {
                    eprintln!("--capture-gpu requires a PNG path, width, and height");
                    std::process::exit(2);
                };
                let width = width
                    .parse::<u32>()
                    .ok()
                    .filter(|n| *n > 0)
                    .expect("positive capture width");
                let height = height
                    .parse::<u32>()
                    .ok()
                    .filter(|n| *n > 0)
                    .expect("positive capture height");
                gpu_capture = Some((path, width, height));
            }
            "--capture-scale" => {
                capture_scale = args
                    .next()
                    .and_then(|v| v.parse::<f32>().ok())
                    .filter(|n| *n > 0.0)
                    .expect("--capture-scale requires a positive device pixel ratio");
            }
            "--export-client" => {
                export_client = Some(args.next().expect("--export-client requires a path"));
            }
            "--theme" => {
                theme = Some(args.next().expect("--theme requires a name"));
            }
            "--sign-in-site" => {
                let site = args.next().expect("--sign-in-site requires the app's web site URL");
                #[cfg(feature = "native-sign-in")]
                orbital_client_dioxus::sign_in::desktop::set_site(site);
                #[cfg(not(feature = "native-sign-in"))]
                {
                    eprintln!("--sign-in-site requires the native-sign-in feature: {site}");
                    std::process::exit(2);
                }
            }
            "--server" => {
                let url = args.next().expect("--server requires a URL");
                #[cfg(feature = "native-http")]
                {
                    server_url = Some(url);
                }
                #[cfg(not(feature = "native-http"))]
                {
                    eprintln!("--server requires the native-http feature: {url}");
                    std::process::exit(2);
                }
            }
            _ if arg.starts_with("--") => {
                eprintln!("unknown flag: {arg}");
                std::process::exit(2);
            }
            _ => schema_path = Some(arg),
        }
    }
    let Some(schema_path) = schema_path else {
        eprintln!("usage: orbital-native-preview <schema.orb> [--css <file.css>]... [--theme NAME] [--server URL] [--events A,B,C] [--navigate PATH]... [--event NAME PAYLOAD_JSON]... [--capture-gpu PNG WIDTH HEIGHT] [--capture-scale DPR]");
        std::process::exit(2);
    };

    orbital_client_dioxus::app::THEME.with(|current| *current.borrow_mut() = theme);

    let resolved_dir = std::env::temp_dir().join(format!("orbital-native-preview-{}", std::process::id()));
    std::fs::create_dir_all(&resolved_dir).unwrap_or_else(|e| panic!("{}: {e}", resolved_dir.display()));
    let resolved_file = resolved_dir.join("program.orb");
    let schema_json = orbital_client_dioxus::shell::orb_resolve_to(std::path::Path::new(&schema_path), &resolved_file)
        .unwrap_or_else(|e| panic!("failed to resolve {schema_path}: {e}"));
    let lazy: std::sync::Arc<dyn orbital_core::runtime::LazySource> =
        std::sync::Arc::new(orbital_core::runtime::FileLazySource::beside(&resolved_file));
    if let Some(path) = export_client {
        let mut program: serde_json::Value =
            serde_json::from_str(&schema_json).expect("resolved program JSON");
        let orbitals: orbital_core::Value = serde_json::from_value(program["orbitals"].clone()).expect("resolved orbitals");
        let metadata = orbital_core::json_value::value_to_json(&orbital_core::Value::object(
            orbital_core::effects::runs_on::client_program_metadata(&orbitals).expect("client metadata"),
        ));
        let root = program.as_object_mut().expect("resolved program object");
        let slot = root
            .entry("_metadata")
            .or_insert_with(|| serde_json::json!({}));
        slot.as_object_mut()
            .expect("metadata object")
            .extend(metadata.as_object().cloned().into_iter().flatten());
        let language =
            orbital_core::language_data::language_bundle_json().expect("installed language bundle");
        let language_path = std::path::Path::new(&path).with_file_name("language.json");
        std::fs::write(language_path, language).expect("write language bundle");
        std::fs::write(
            path,
            serde_json::to_vec(&program).expect("client program JSON"),
        )
        .expect("write client program");
        return;
    }
    let css_texts: Vec<String> = if css_paths.is_empty() {
        if orbital_client_dioxus::app::THEME.with(|cell| cell.borrow().is_some()) {
            eprintln!("--theme paints the program's compiled themes sheet: pass it with --css <themes.css> (written beside the program by `orb compile`)");
            std::process::exit(2);
        }
        orbital_client_dioxus::styles::stylesheets()
    } else {
        css_paths
            .iter()
            .map(|p| {
                std::fs::read_to_string(p).unwrap_or_else(|e| panic!("failed to read css {p}: {e}"))
            })
            .collect()
    };

    if !events.is_empty() || !paths.is_empty() || gpu_capture.is_some() {
        // Scripted-event mode: mount, fire the list, print the snapshot — no
        // window (the headless harness grows from this).
        #[cfg(feature = "native-http")]
        if let Some(url) = server_url.as_deref() {
            let schema = orbital_core::schema::parse_schema(&schema_json)
                .unwrap_or_else(|e| panic!("parse schema failed: {e}"));
            let bridge = std::sync::Arc::new(orbital_core::client::SyncServerBridge::new(url));
            orbital_client_dioxus::shell::mount(schema, bridge, Some(lazy.clone()), orbital_core::runtime::config::ProgramHalves::Split)
                .unwrap_or_else(|e| panic!("server mount failed: {e}"));
        } else {
            headless_mount(&schema_json, lazy.clone());
        }
        #[cfg(not(feature = "native-http"))]
        headless_mount(&schema_json, lazy.clone());
        for path in &paths {
            let (page, status) = orbital_client_dioxus::shell::with_core(|core| {
                core.post(orbital_core::client::client_kernel::ClientIn::Navigate { path: path.clone(), params: None, crumb: None, replace: None });
                core.run_blocking();
                (core.current_page.clone(), core.status_message.clone())
            })
            .unwrap_or_else(|e| panic!("navigate {path} failed: {e}"));
            eprintln!("navigate {path}: page {page:?} status {status:?}");
        }
        for (event, payload) in &events {
            orbital_client_dioxus::shell::drive_event(event, payload)
                .unwrap_or_else(|e| panic!("event {event} failed: {e}"));
        }
        if let Some((path, width, height)) = gpu_capture {
            orbital_client_dioxus::app::CSS_TEXT.with(|cell| *cell.borrow_mut() = css_texts);
            orbital_client_dioxus::offscreen::capture_gpu_png_scaled(
                std::path::Path::new(&path),
                width,
                height,
                capture_scale,
                false,
            )
            .unwrap_or_else(|e| panic!("GPU capture {path} failed: {e}"));
        }
        let snap = orbital_client_dioxus::shell::snapshot_json().expect("snapshot after mount");
        println!("{snap}");
        return;
    }

    let title = format!(
        "Orbital · Dioxus Native — {}",
        std::path::Path::new(&schema_path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("schema")
    );
    let schema = orbital_core::schema::parse_schema(&schema_json).unwrap_or_else(|e| panic!("parse schema failed: {e}"));
    #[cfg(feature = "native-http")]
    if let Some(url) = server_url {
        orbital_client_dioxus::native::start_server(schema, &url, Some(lazy), css_texts, &title)
            .unwrap_or_else(|e| panic!("native server start failed: {e}"));
        return;
    }
    orbital_client_dioxus::native::start(schema, Some(lazy), css_texts, &title)
        .unwrap_or_else(|e| panic!("native start failed: {e}"));
}

#[cfg(not(target_arch = "wasm32"))]
fn headless_mount(schema_json: &str, lazy: std::sync::Arc<dyn orbital_core::runtime::LazySource>) {
    let schema = orbital_core::schema::parse_schema(schema_json).unwrap_or_else(|e| panic!("parse schema failed: {e}"));
    orbital_client_dioxus::shell::mount_schema(schema, Some(lazy), None).unwrap_or_else(|e| panic!("mount failed: {e}"));
}

/// wasm32 stub — see the module docs. The browser entry point is the
/// `WebHandle` bridge in `src/wasm.rs`, not this bin.
#[cfg(target_arch = "wasm32")]
fn main() {}
