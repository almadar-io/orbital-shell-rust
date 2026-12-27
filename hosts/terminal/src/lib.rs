use super::{PatternRenderer, TuiApp};
use crossterm::event::{self, DisableMouseCapture, EnableMouseCapture, Event, KeyEventKind};
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use crossterm::ExecutableCommand;
use orbital_core::client::bridge::{KernelBridge, ServerBridge};
use orbital_core::client::client_core::ClientCore;
use orbital_core::client::http::SyncServerBridge;
use orbital_core::runtime::config::ProgramHalves;
use orbital_core::OrbitalSchema;
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;
use std::io::{self, Stdout};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tracing::info;

/// Run the terminal UI application with the default renderer set.
pub fn run(schema_path: &Path, server_url: Option<&str>) -> anyhow::Result<()> {
    run_with_renderers(schema_path, server_url, Vec::new())
}

/// Run the terminal UI application with additional custom renderers.
pub fn run_with_renderers(
    schema_path: &Path,
    server_url: Option<&str>,
    renderers: Vec<Box<dyn PatternRenderer>>,
) -> anyhow::Result<()> {
    let schema = orbital_core::schema::parse_schema_file(schema_path)?;
    let (bridge, halves) = bridge(&schema, server_url)?;
    let core = ClientCore::reading(schema, Some(bridge), None, halves, orbital_core::runtime::config::HostScheduler::CallingThread);
    let mut app = TuiApp::with_core(core, renderers);

    setup_terminal()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let result = run_app(&mut terminal, &mut app);
    restore_terminal()?;
    result
}

fn setup_terminal() -> io::Result<()> {
    enable_raw_mode()?;
    io::stdout().execute(EnterAlternateScreen)?;
    io::stdout().execute(EnableMouseCapture)?;
    Ok(())
}

fn restore_terminal() -> io::Result<()> {
    disable_raw_mode()?;
    io::stdout().execute(DisableMouseCapture)?;
    io::stdout().execute(LeaveAlternateScreen)?;
    Ok(())
}

fn run_app(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    app: &mut TuiApp,
) -> anyhow::Result<()> {
    loop {
        terminal.draw(|frame| app.draw(frame))?;

        // One round of the events queued during rendering, per frame.
        app.settle_round();

        if event::poll(Duration::from_millis(100))? {
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press && app.handle_key_event(key) => break,
                Event::Mouse(mouse) => app.handle_mouse_event(mouse),
                _ => {}
            }
        }
    }
    Ok(())
}

/// The transport for a terminal app: a server at `server_url`, else the
/// in-process kernel (offline), with the program's halves each states (EXEC-TICK-3).
fn bridge(
    schema: &OrbitalSchema,
    server_url: Option<&str>,
) -> anyhow::Result<(Arc<dyn ServerBridge>, ProgramHalves)> {
    Ok(match server_url {
        Some(url) => (Arc::new(SyncServerBridge::new(url)), ProgramHalves::Split),
        None => {
            let kernel = KernelBridge::new(schema.clone(), orbital_core::runtime::config::HostScheduler::CallingThread)
                .map_err(|e| anyhow::anyhow!("kernel bridge: {e}"))?;
            (Arc::new(kernel), ProgramHalves::Whole)
        }
    })
}

impl TuiApp {
    /// Build the app over `bridge` (none: offline) and mount the first page.
    pub fn new(
        schema: OrbitalSchema,
        bridge: Option<Arc<dyn ServerBridge>>,
        renderers: Vec<Box<dyn PatternRenderer>>,
    ) -> anyhow::Result<Self> {
        info!(schema = %schema.name, "Creating TUI app");
        let core = ClientCore::reading(schema, bridge, None, ProgramHalves::Whole, orbital_core::runtime::config::HostScheduler::CallingThread);
        Ok(Self::with_core(core, renderers))
    }
}
