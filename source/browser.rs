use std::{
    collections::HashSet,
    io,
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui_image::picker::Picker;

use crate::{
    BoxError,
    actions::{Action, ActionContext, Bindings},
    app::{App, EntryId, InputMode, SourceRevision, is_supported_image},
    clipboard,
    config::RuntimeSettings,
    graphics,
    inspection::{DecodedSources, Inspection, InspectionDisplay, InspectionKey, ViewState, Zoom},
    kitty::KittySession,
    monitor::{CollectionChange, CollectionMonitor},
    refresh::{RevisionCheck, RevisionMonitor},
    scan::{self, ScanEvent},
    settings::{BackgroundMode, DEFAULT_THUMBNAIL_SIZE, ThumbnailQuality, ThumbnailSize},
    terminal::{AppTerminal, TerminalSession, TerminalTarget},
    thumbnails::{ThumbnailKey, Thumbnails},
    ui::{self, ComparisonOptions, FilmstripLayout, GridLayout, InspectionOptions, RenderOptions},
};

const FRAME_INTERVAL: Duration = Duration::from_millis(33);
/// Delays after a frame that transmitted Kitty image data at which a
/// state-neutral repaint nudge is written. The terminal resolves new virtual
/// placements only on a repaint that follows the transmitting input burst;
/// the second nudge covers slow renderers.
const REPAINT_NUDGE_DELAYS: [Duration; 2] = [Duration::from_millis(50), Duration::from_millis(300)];
/// Poll interval while no scan, thumbnail, inspection, or cleanup work is
/// pending; this also wakes the loop to schedule source revision checks.
const IDLE_INTERVAL: Duration = Duration::from_millis(250);
const REVISION_INTERVAL: Duration = Duration::from_secs(1);
/// Time one frame spends taking scan results, keeping input responsive while
/// a fast scan fills a large collection.
const SCAN_DRAIN_BUDGET: Duration = Duration::from_millis(8);
const PREFETCH_ROWS: usize = 1;
/// Further ready input events handled before the next frame.
const MAX_COALESCED_EVENTS: usize = 64;
/// Strip cells requested beyond each visible end so paging finds them ready.
const FILMSTRIP_PREFETCH: usize = 2;

pub(crate) enum BrowseOutcome {
    Completed,
    Cancelled,
    Selection(Vec<PathBuf>),
}

pub(crate) fn run(
    path: PathBuf,
    settings: RuntimeSettings,
    selection_mode: bool,
    input_paths: Option<Vec<PathBuf>>,
) -> Result<BrowseOutcome, BoxError> {
    let target = StartupTarget::resolve(&path)?;

    let mut terminal = TerminalSession::new(TerminalTarget::for_result_mode(selection_mode))?;
    let (picker, protocol_name) =
        graphics::select_picker(settings.graphics_protocol, !selection_mode);
    let kitty_session = KittySession::from_process();
    let mut browser = Browser::new(
        target.root,
        picker,
        protocol_name,
        settings,
        selection_mode,
        input_paths,
        kitty_session.clone(),
    );
    if let Some((path, revision)) = target.image {
        browser.open_startup_image(path, revision);
    }
    let loop_result = browser.run(terminal.terminal_mut());
    let close_result = close(
        browser,
        &kitty_session,
        terminal.terminal_mut().backend_mut(),
    );
    terminal.restore();
    loop_result?;
    Ok(close_result?)
}

struct StartupTarget {
    root: PathBuf,
    image: Option<(PathBuf, SourceRevision)>,
}

impl StartupTarget {
    fn resolve(path: &std::path::Path) -> Result<Self, BoxError> {
        use crate::diagnostics::Diagnostic;

        let resolved = path.canonicalize().map_err(|error| {
            Diagnostic::new(
                format!("cannot open {}: {error}", path.display()),
                "Check that the path exists and that you have permission to read it.",
            )
        })?;
        if resolved.is_dir() {
            return Ok(Self {
                root: resolved,
                image: None,
            });
        }
        if !resolved.is_file() || !is_supported_image(&resolved) {
            return Err(Diagnostic::new(
                format!("not a supported image or directory: {}", resolved.display()),
                "Pass a directory or a JPEG, PNG, GIF, WebP, TIFF, BMP, or SVG image.",
            )
            .into());
        }
        let revision = scan::revision_for(&resolved).map_err(|()| {
            Diagnostic::new(
                format!("cannot read image metadata: {}", resolved.display()),
                "Check that the image still exists and is readable.",
            )
        })?;
        Ok(Self {
            root: resolved
                .parent()
                .expect("regular file has a parent")
                .to_path_buf(),
            image: Some((resolved, revision)),
        })
    }
}

/// Finishes the browser and releases every terminal-side image it still owns.
///
/// Dropping the browser queues deletions for all transmitted Kitty images, so
/// the drain must run afterwards and before the terminal is restored.
fn close(
    browser: Browser,
    kitty_session: &KittySession,
    writer: &mut dyn io::Write,
) -> io::Result<BrowseOutcome> {
    let outcome = browser.finish();
    kitty_session.drain_cleanup(writer)?;
    Ok(outcome)
}

struct Browser {
    app: App,
    scanner: mpsc::Receiver<ScanEvent>,
    /// Directory collections are monitored once their scan is done; explicit
    /// file lists are not.
    monitor_collection: bool,
    monitor: Option<CollectionMonitor>,
    /// Deleted paths whose entries stay until the grid is shown.
    deleted: HashSet<Arc<Path>>,
    revisions: RevisionMonitor,
    next_revision_check: Instant,
    thumbnails: Thumbnails,
    kitty_session: KittySession,
    inspection: Inspection,
    comparison_inspection: Inspection,
    view: BrowserView,
    inspection_size: ratatui::layout::Size,
    inspection_key: Option<InspectionKey>,
    comparison_size: ratatui::layout::Size,
    comparison_key: Option<InspectionKey>,
    protocol_name: String,
    grid: GridLayout,
    viewport_ids: Vec<EntryId>,
    viewport_size: ratatui::layout::Size,
    viewport_quality: ThumbnailQuality,
    viewport_generation: u64,
    thumbnail_size: ThumbnailSize,
    thumbnail_quality: ThumbnailQuality,
    bindings: Bindings,
    show_help: bool,
    debug_status: bool,
    background: BackgroundMode,
    filmstrip: bool,
    filmstrip_layout: Option<FilmstripLayout>,
    running: bool,
    selection_mode: bool,
    confirmed: bool,
    repaint_nudges: Vec<Instant>,
    /// OSC 52 sequence waiting to be written outside frame rendering.
    pending_clipboard: Option<String>,
    /// Status shown until the next key press.
    notice: Option<String>,
}

#[derive(Clone, Copy, Debug)]
enum BrowserView {
    Grid,
    Inspect(ViewState),
    Compare(CompareState),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ComparePane {
    Reference,
    Candidate,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct CompareState {
    pub(crate) reference_id: EntryId,
    pub(crate) reference_view: ViewState,
    pub(crate) candidate_view: ViewState,
    pub(crate) active: ComparePane,
    pub(crate) synchronized: bool,
}

impl CompareState {
    fn mutate_view(&mut self, mutation: impl FnOnce(&mut ViewState)) {
        let active = match self.active {
            ComparePane::Reference => &mut self.reference_view,
            ComparePane::Candidate => &mut self.candidate_view,
        };
        mutation(active);
        if self.synchronized {
            let shared = *active;
            self.reference_view = shared;
            self.candidate_view = shared;
        }
    }

    fn toggle_sync(&mut self) {
        self.synchronized = !self.synchronized;
        if self.synchronized {
            let shared = match self.active {
                ComparePane::Reference => self.reference_view,
                ComparePane::Candidate => self.candidate_view,
            };
            self.reference_view = shared;
            self.candidate_view = shared;
        }
    }

    fn recenter_candidate(&mut self) {
        self.candidate_view.recenter();
        if self.synchronized {
            self.reference_view.recenter();
        }
    }
}

impl Browser {
    fn open_startup_image(&mut self, path: PathBuf, revision: SourceRevision) {
        let id = self.app.add_path(path, revision);
        self.app.integrate_pending();
        self.app.selected = self
            .app
            .filtered
            .iter()
            .position(|entry| *entry == id)
            .unwrap_or(0);
        self.handle_normal_action(Some(Action::OpenInspect));
    }

    fn new(
        root: PathBuf,
        picker: Picker,
        protocol_name: String,
        settings: RuntimeSettings,
        selection_mode: bool,
        input_paths: Option<Vec<PathBuf>>,
        kitty_session: KittySession,
    ) -> Self {
        let decoded_sources = DecodedSources::new(settings.decoded_cache_bytes);
        let inspection = Inspection::with_session(
            picker.clone(),
            decoded_sources.clone(),
            kitty_session.clone(),
        );
        let comparison_inspection =
            Inspection::with_session(picker.clone(), decoded_sources, kitty_session.clone());
        Self {
            monitor_collection: input_paths.is_none(),
            monitor: None,
            deleted: HashSet::new(),
            scanner: match input_paths {
                Some(paths) => scan::start_paths(root.clone(), paths),
                None => scan::start(root.clone()),
            },
            app: App::new(root),
            revisions: RevisionMonitor::new(),
            next_revision_check: Instant::now(),
            thumbnails: Thumbnails::with_session(picker, kitty_session.clone()),
            kitty_session,
            inspection,
            comparison_inspection,
            view: BrowserView::Grid,
            inspection_size: Default::default(),
            inspection_key: None,
            comparison_size: Default::default(),
            comparison_key: None,
            protocol_name,
            grid: GridLayout {
                area: Default::default(),
                columns: 1,
                rows: 1,
                cell_width: 0,
                cell_height: 0,
                image_size: Default::default(),
            },
            viewport_ids: Vec::new(),
            viewport_size: Default::default(),
            viewport_quality: settings.thumbnail_quality,
            viewport_generation: 0,
            thumbnail_size: settings.thumbnail_size,
            thumbnail_quality: settings.thumbnail_quality,
            bindings: settings.bindings,
            show_help: false,
            debug_status: settings.debug_status,
            background: settings.background,
            filmstrip: settings.filmstrip,
            filmstrip_layout: None,
            running: true,
            selection_mode,
            confirmed: false,
            repaint_nudges: Vec::new(),
            pending_clipboard: None,
            notice: None,
        }
    }

    fn run(&mut self, terminal: &mut AppTerminal) -> Result<(), BoxError> {
        let mut dirty = true;
        while self.running {
            let frame_started = Instant::now();
            dirty |= self.drain_background_work();
            self.schedule_revision_check(frame_started);
            dirty |= self.kitty_session.drain_cleanup(terminal.backend_mut())? > 0;
            self.write_due_repaint_nudges(terminal.backend_mut(), frame_started)?;
            self.write_pending_clipboard(terminal.backend_mut())?;
            if dirty {
                self.render_frame(terminal)?;
                dirty = self.schedule_work();
            }

            let now = Instant::now();
            let wait = self
                .poll_wait(now)
                .saturating_sub(now.duration_since(frame_started));
            if event::poll(wait)? {
                dirty |= self.handle_event(event::read()?);
                // Handle a key-repeat burst before drawing; the cap keeps
                // rendering responsive under an input flood.
                for _ in 0..MAX_COALESCED_EVENTS {
                    if !self.running || !event::poll(Duration::ZERO)? {
                        break;
                    }
                    dirty |= self.handle_event(event::read()?);
                }
            }
        }
        Ok(())
    }

    /// Time to wait for input: the frame or idle interval, shortened so a due
    /// repaint nudge is not delayed past its schedule.
    fn poll_wait(&self, now: Instant) -> Duration {
        let interval = poll_interval(self.has_background_work());
        self.repaint_nudges
            .iter()
            .map(|due| due.saturating_duration_since(now))
            .min()
            .map_or(interval, |until_nudge| interval.min(until_nudge))
    }

    /// Writes one repaint nudge when at least one scheduled nudge is due and
    /// drops every due entry. Returns how many entries were due.
    fn write_due_repaint_nudges(
        &mut self,
        writer: &mut dyn io::Write,
        now: Instant,
    ) -> io::Result<usize> {
        let due = self.repaint_nudges.iter().filter(|at| **at <= now).count();
        if due == 0 {
            return Ok(0);
        }
        self.repaint_nudges.retain(|at| *at > now);
        KittySession::write_repaint_nudge(writer)?;
        Ok(due)
    }

    fn write_pending_clipboard(&mut self, writer: &mut dyn io::Write) -> io::Result<()> {
        if let Some(sequence) = self.pending_clipboard.take() {
            writer.write_all(sequence.as_bytes())?;
            writer.flush()?;
        }
        Ok(())
    }

    /// Queues the marked images' paths, or the focused image's path, for the
    /// terminal clipboard and reports the result in the notice.
    fn copy_paths(&mut self, relative: bool) {
        let paths = if self.app.marked_count() > 0 {
            self.app.marked_paths()
        } else {
            self.app
                .selected_entry()
                .map(|entry| entry.path.to_path_buf())
                .into_iter()
                .collect()
        };
        if paths.is_empty() {
            self.notice = Some("nothing to copy".into());
            return;
        }
        let text = clipboard::text(&paths, relative.then_some(self.app.root.as_path()));
        if text.len() > clipboard::MAX_TEXT_BYTES {
            self.notice = Some(format!(
                "{} paths exceed the {} KiB clipboard limit; nothing was sent",
                paths.len(),
                clipboard::MAX_TEXT_BYTES / 1024
            ));
            return;
        }
        self.pending_clipboard = Some(clipboard::osc52(&text));
        let kind = if relative { "relative" } else { "absolute" };
        self.notice = Some(match paths.len() {
            1 => format!("sent the {kind} path to the terminal clipboard"),
            count => format!("sent {count} {kind} paths to the terminal clipboard"),
        });
    }

    /// Draws one frame and, when it transmitted Kitty image data, schedules
    /// the repaint nudges so the new placements are painted without input.
    fn render_frame(&mut self, terminal: &mut AppTerminal) -> Result<(), BoxError> {
        self.render_frame_at(terminal, Instant::now())
    }

    fn render_frame_at(
        &mut self,
        terminal: &mut AppTerminal,
        now: Instant,
    ) -> Result<(), BoxError> {
        self.prepare_render_visibility();
        terminal.draw(|frame| match self.view {
            BrowserView::Grid => {
                self.grid = ui::render_grid(
                    frame,
                    &mut self.app,
                    &mut self.thumbnails,
                    RenderOptions {
                        protocol_name: &self.protocol_name,
                        thumbnail_size: self.thumbnail_size,
                        thumbnail_quality: self.thumbnail_quality,
                        bindings: &self.bindings,
                        show_help: self.show_help,
                        debug_status: self.debug_status,
                        selection_mode: self.selection_mode,
                        notice: self.notice.as_deref(),
                    },
                );
            }
            BrowserView::Inspect(state) => {
                let display = self
                    .inspection_key
                    .map(|key| self.inspection.display(key))
                    .unwrap_or(InspectionDisplay::Loading);
                let layout = ui::render_inspection(
                    frame,
                    &self.app,
                    &mut self.thumbnails,
                    InspectionOptions {
                        display,
                        state,
                        background: self.background,
                        bindings: &self.bindings,
                        show_help: self.show_help,
                        debug_status: self.debug_status,
                        protocol_name: &self.protocol_name,
                        selection_mode: self.selection_mode,
                        filmstrip: self.filmstrip,
                        thumbnail_quality: self.thumbnail_quality,
                        notice: self.notice.as_deref(),
                    },
                );
                self.inspection_size = layout.image_size;
                self.filmstrip_layout = layout.filmstrip;
            }
            BrowserView::Compare(state) => {
                let reference_display = self
                    .inspection_key
                    .map(|key| self.inspection.display(key))
                    .unwrap_or(InspectionDisplay::Loading);
                let candidate_display = self
                    .comparison_key
                    .map(|key| self.comparison_inspection.display(key))
                    .unwrap_or(InspectionDisplay::Loading);
                let sizes = ui::render_comparison(
                    frame,
                    &self.app,
                    ComparisonOptions {
                        state,
                        reference_display,
                        candidate_display,
                        background: self.background,
                        bindings: &self.bindings,
                        show_help: self.show_help,
                        debug_status: self.debug_status,
                        protocol_name: &self.protocol_name,
                        selection_mode: self.selection_mode,
                    },
                );
                self.inspection_size = sizes[0];
                self.comparison_size = sizes[1];
            }
        })?;
        if self.kitty_session.take_transmissions() > 0 {
            self.repaint_nudges
                .extend(REPAINT_NUDGE_DELAYS.iter().map(|delay| now + *delay));
        }
        Ok(())
    }

    fn finish(self) -> BrowseOutcome {
        if self.confirmed {
            BrowseOutcome::Selection(self.app.marked_paths())
        } else if self.selection_mode {
            BrowseOutcome::Cancelled
        } else {
            BrowseOutcome::Completed
        }
    }

    fn has_background_work(&self) -> bool {
        !self.app.scan_done
            || self.thumbnails.pending_count() > 0
            || self.inspection.is_pending()
            || self.comparison_inspection.is_pending()
            || self.kitty_session.has_pending_cleanup()
    }

    fn drain_background_work(&mut self) -> bool {
        let mut changed = false;
        if !self.app.scan_done {
            let app = &mut self.app;
            let drained = scan::drain(&self.scanner, SCAN_DRAIN_BUDGET, |path, revision| {
                app.add_path(path, revision);
            });
            self.app.scan_errors += drained.errors;
            self.app.scan_done = drained.done;
            changed |= drained.found > 0 || drained.errors > 0 || drained.done;
            changed |= self.app.integrate_pending();
            if drained.done && self.monitor_collection {
                let known = self.app.entries.iter().map(|entry| entry.path.clone());
                self.monitor = Some(CollectionMonitor::start(
                    self.app.root.clone(),
                    known.collect(),
                ));
            }
        }
        changed |= self.drain_collection_changes();
        for change in self.revisions.drain() {
            changed |= self
                .app
                .update_revision(change.id, change.previous, change.current);
        }
        let (completed, errors) = self.thumbnails.drain();
        self.app.thumbnail_errors += errors;
        let inspection_changed = self.inspection.drain();
        let comparison_changed = self.comparison_inspection.drain();
        changed || completed > 0 || inspection_changed || comparison_changed
    }

    /// Applies collection changes within the scan budget of one frame.
    fn drain_collection_changes(&mut self) -> bool {
        let started = Instant::now();
        let mut changed = false;
        while let Some(change) = self.monitor.as_ref().and_then(CollectionMonitor::try_next) {
            match change {
                CollectionChange::Added(batch) => {
                    for (path, revision) in batch {
                        self.deleted.remove(path.as_path());
                        self.app.add_path(path, revision);
                    }
                    changed = true;
                }
                CollectionChange::Removed(paths) => self.deleted.extend(paths),
            }
            if started.elapsed() >= SCAN_DRAIN_BUDGET {
                break;
            }
        }
        changed |= self.app.integrate_pending();
        // Do not pull an open image away from under the user.
        if !self.deleted.is_empty() && matches!(self.view, BrowserView::Grid) {
            changed |= self.app.remove_paths(self.deleted.drain());
        }
        changed
    }

    fn revision_checks(&self) -> Vec<RevisionCheck> {
        let ids = match self.view {
            BrowserView::Grid => self
                .app
                .viewport_entry_ids(self.grid.columns, self.grid.rows, PREFETCH_ROWS)
                .collect::<Vec<_>>(),
            BrowserView::Inspect(_) => self
                .app
                .selected_entry()
                .map(|entry| entry.id)
                .into_iter()
                .collect(),
            BrowserView::Compare(state) => std::iter::once(state.reference_id)
                .chain(self.app.selected_entry().map(|entry| entry.id))
                .collect(),
        };
        ids.into_iter()
            .filter_map(|id| self.app.entry(id))
            .map(|entry| RevisionCheck {
                id: entry.id,
                path: entry.path.clone(),
                previous: entry.revision,
            })
            .collect()
    }

    fn schedule_revision_check(&mut self, now: Instant) {
        if now < self.next_revision_check || self.revisions.is_pending() {
            return;
        }
        self.revisions.request(self.revision_checks());
        self.next_revision_check = now + REVISION_INTERVAL;
    }

    fn schedule_work(&mut self) -> bool {
        match self.view {
            BrowserView::Grid => self.schedule_viewport(),
            BrowserView::Inspect(state) => self.schedule_inspection(state),
            BrowserView::Compare(state) => self.schedule_comparison(state),
        }
    }

    fn prepare_render_visibility(&mut self) {
        match self.view {
            BrowserView::Grid => {
                self.inspection.update_visible(None);
                self.comparison_inspection.update_visible(None);
            }
            BrowserView::Inspect(_) => {
                // The renderer publishes visible filmstrip thumbnails itself.
                self.inspection.update_visible(self.inspection_key);
                self.comparison_inspection.update_visible(None);
            }
            BrowserView::Compare(_) => {
                self.thumbnails.update_visible([]);
                self.inspection.update_visible(self.inspection_key);
                self.comparison_inspection
                    .update_visible(self.comparison_key);
            }
        }
    }

    fn schedule_viewport(&mut self) -> bool {
        let ids = self
            .app
            .viewport_request_ids(self.grid.columns, self.grid.rows, PREFETCH_ROWS);
        self.schedule_thumbnails(ids, self.grid.image_size)
    }

    /// Requests thumbnails of one size, beginning a new generation whenever the
    /// requested set changes so workers skip superseded grid or strip work.
    fn schedule_thumbnails(&mut self, ids: Vec<EntryId>, size: ratatui::layout::Size) -> bool {
        if ids != self.viewport_ids
            || size != self.viewport_size
            || self.thumbnail_quality != self.viewport_quality
        {
            self.viewport_generation = self.thumbnails.begin_generation();
            self.viewport_ids.clone_from(&ids);
            self.viewport_size = size;
            self.viewport_quality = self.thumbnail_quality;
        }
        let mut scheduled = false;
        for id in ids {
            if let Some(entry) = self.app.entry(id) {
                scheduled |= self.thumbnails.request(
                    ThumbnailKey {
                        entry_id: entry.id,
                        revision: entry.revision,
                        size,
                        quality: self.thumbnail_quality,
                    },
                    entry.path.clone(),
                    self.viewport_generation,
                );
            }
        }
        scheduled
    }

    /// Filmstrip entries, visible cells first, then the prefetch margins.
    fn filmstrip_ids(&self, filmstrip: FilmstripLayout) -> Vec<EntryId> {
        let filtered = &self.app.filtered;
        let window = filmstrip.window(self.app.selected, filtered.len());
        let before = window.start.saturating_sub(FILMSTRIP_PREFETCH)..window.start;
        let after = window.end..(window.end + FILMSTRIP_PREFETCH).min(filtered.len());
        filtered[window]
            .iter()
            .chain(filtered[after].iter())
            .chain(filtered[before].iter().rev())
            .copied()
            .collect()
    }

    fn schedule_inspection(&mut self, state: ViewState) -> bool {
        let Some(entry) = self.app.selected_entry() else {
            // An emptied filter leaves nothing to inspect.
            self.inspection_key = None;
            self.view = BrowserView::Grid;
            return true;
        };
        let key = InspectionKey {
            entry_id: entry.id,
            revision: entry.revision,
            size: self.inspection_size,
            zoom: state.zoom,
            center_x: state.center_x,
            center_y: state.center_y,
            background: self.background,
            quality: self.thumbnail_quality,
        };
        self.inspection_key = Some(key);
        let mut scheduled = self.inspection.request(key, entry.path.clone());
        if self.filmstrip
            && let Some(filmstrip) = self.filmstrip_layout
        {
            let ids = self.filmstrip_ids(filmstrip);
            scheduled |= self.schedule_thumbnails(ids, filmstrip.image_size);
        }
        scheduled
    }

    fn schedule_comparison(&mut self, state: CompareState) -> bool {
        let Some(candidate) = self.app.selected_entry() else {
            self.view = BrowserView::Grid;
            return false;
        };
        if candidate.id == state.reference_id
            || self.app.filtered_position(state.reference_id).is_none()
        {
            self.view = BrowserView::Grid;
            return false;
        }
        let candidate_id = candidate.id;
        let candidate_revision = candidate.revision;
        let candidate_path = candidate.path.clone();
        let Some(reference) = self.app.entry(state.reference_id) else {
            self.view = BrowserView::Grid;
            return false;
        };
        let reference_key = InspectionKey {
            entry_id: reference.id,
            revision: reference.revision,
            size: self.inspection_size,
            zoom: state.reference_view.zoom,
            center_x: state.reference_view.center_x,
            center_y: state.reference_view.center_y,
            background: self.background,
            quality: self.thumbnail_quality,
        };
        let reference_path = reference.path.clone();
        let candidate_key = InspectionKey {
            entry_id: candidate_id,
            revision: candidate_revision,
            size: self.comparison_size,
            zoom: state.candidate_view.zoom,
            center_x: state.candidate_view.center_x,
            center_y: state.candidate_view.center_y,
            background: self.background,
            quality: self.thumbnail_quality,
        };
        self.inspection_key = Some(reference_key);
        self.comparison_key = Some(candidate_key);
        self.inspection.request(reference_key, reference_path)
            | self
                .comparison_inspection
                .request(candidate_key, candidate_path)
    }

    fn handle_event(&mut self, event: Event) -> bool {
        let Event::Key(key) = event else {
            return matches!(event, Event::Resize(_, _));
        };
        if key.kind != KeyEventKind::Press && key.kind != KeyEventKind::Repeat {
            return false;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.running = false;
            return false;
        }
        self.notice = None;

        let context = match self.view {
            BrowserView::Inspect(_) => ActionContext::Inspect,
            BrowserView::Compare(_) => ActionContext::Compare,
            BrowserView::Grid => match self.app.mode {
                InputMode::Normal => ActionContext::Normal,
                InputMode::Search => ActionContext::Search,
            },
        };
        let action = self.bindings.action(context, key);
        if self.show_help {
            match action {
                Some(Action::ToggleHelp)
                | Some(Action::CancelSearch)
                | Some(Action::CloseInspect) => self.show_help = false,
                Some(Action::Quit) => self.running = false,
                _ if key.code == KeyCode::Esc => self.show_help = false,
                _ => {}
            }
            return self.running;
        }

        match self.view {
            BrowserView::Inspect(_) => self.handle_inspect_action(action),
            BrowserView::Compare(_) => self.handle_compare_action(action),
            BrowserView::Grid => match self.app.mode {
                InputMode::Normal => self.handle_normal_action(action),
                InputMode::Search => self.handle_search_key(action, key),
            },
        }
        self.running
    }

    fn handle_normal_action(&mut self, action: Option<Action>) {
        match action {
            Some(Action::Quit) => self.running = false,
            Some(Action::StartSearch) => self.app.start_search(),
            Some(Action::ToggleSort) => self.app.toggle_sort(),
            Some(Action::ThumbnailLarger) => {
                self.thumbnail_size = self.thumbnail_size.larger_for_grid(
                    self.grid.area.width,
                    self.grid.area.height,
                    self.grid.columns,
                    self.grid.rows,
                );
            }
            Some(Action::ThumbnailSmaller) => {
                self.thumbnail_size = self.thumbnail_size.smaller_for_grid(
                    self.grid.area.width,
                    self.grid.area.height,
                    self.grid.columns,
                    self.grid.rows,
                );
            }
            Some(Action::ThumbnailReset) => {
                self.thumbnail_size = DEFAULT_THUMBNAIL_SIZE;
            }
            Some(Action::SetQuality(level)) => {
                self.thumbnail_quality = ThumbnailQuality::from_digit(
                    char::from_digit(u32::from(level), 10)
                        .expect("configured quality actions use levels 1 through 9"),
                )
                .expect("configured quality actions use levels 1 through 9");
            }
            Some(Action::MoveLeft) => self.app.move_left(self.grid.columns, self.grid.rows),
            Some(Action::MoveRight) => self.app.move_right(self.grid.columns, self.grid.rows),
            Some(Action::MoveUp) => self.app.move_up(self.grid.columns, self.grid.rows),
            Some(Action::MoveDown) => self.app.move_down(self.grid.columns, self.grid.rows),
            Some(Action::PageUp) => self.app.page_up(self.grid.columns, self.grid.rows),
            Some(Action::PageDown) => self.app.page_down(self.grid.columns, self.grid.rows),
            Some(Action::First) => self.app.select_first(),
            Some(Action::Last) => self.app.select_last(self.grid.columns, self.grid.rows),
            Some(Action::ToggleHelp) => self.show_help = true,
            Some(Action::ToggleDebug) => self.debug_status = !self.debug_status,
            Some(Action::ToggleMark) => self.app.toggle_mark(),
            Some(Action::MarkRange) => self.app.mark_range(),
            Some(Action::ClearMarks) => self.app.clear_marks(),
            Some(Action::ToggleMarkedOnly) => self.app.toggle_marked_only(),
            Some(Action::CopyPath) => self.copy_paths(false),
            Some(Action::CopyRelativePath) => self.copy_paths(true),
            Some(Action::ConfirmSelection) if self.selection_mode => {
                self.confirmed = true;
                self.running = false;
            }
            Some(Action::OpenInspect) if self.app.selected_entry().is_some() => {
                self.view = BrowserView::Inspect(ViewState::default());
                self.inspection_key = None;
            }
            Some(Action::OpenCompare) => self.start_comparison(),
            _ => {}
        }
    }

    fn start_comparison(&mut self) {
        if self.app.filtered.len() < 2 {
            return;
        }
        let reference_id = self.app.filtered[self.app.selected];
        self.app.selected = if self.app.selected + 1 < self.app.filtered.len() {
            self.app.selected + 1
        } else {
            self.app.selected - 1
        };
        self.view = BrowserView::Compare(CompareState {
            reference_id,
            reference_view: ViewState::default(),
            candidate_view: ViewState::default(),
            active: ComparePane::Reference,
            synchronized: true,
        });
        self.inspection_key = None;
        self.comparison_key = None;
    }

    fn handle_inspect_action(&mut self, action: Option<Action>) {
        match action {
            Some(Action::Quit) => self.running = false,
            Some(Action::CloseInspect) => self.view = BrowserView::Grid,
            Some(Action::PreviousImage) => {
                self.app.move_left(self.grid.columns, self.grid.rows);
                if let BrowserView::Inspect(state) = &mut self.view {
                    state.recenter();
                }
            }
            Some(Action::NextImage) => {
                self.app.move_right(self.grid.columns, self.grid.rows);
                if let BrowserView::Inspect(state) = &mut self.view {
                    state.recenter();
                }
            }
            Some(Action::ToggleFitHundred) => {
                if let BrowserView::Inspect(state) = &mut self.view {
                    state.zoom = state.zoom.toggle_fit_hundred();
                }
            }
            Some(Action::ZoomIn) => {
                if let BrowserView::Inspect(state) = &mut self.view {
                    state.zoom = state.zoom.zoom_in();
                }
            }
            Some(Action::ZoomOut) => {
                if let BrowserView::Inspect(state) = &mut self.view {
                    state.zoom = state.zoom.zoom_out();
                }
            }
            Some(Action::PanLeft) => {
                if let BrowserView::Inspect(state) = &mut self.view {
                    state.pan_left();
                }
            }
            Some(Action::PanRight) => {
                if let BrowserView::Inspect(state) = &mut self.view {
                    state.pan_right();
                }
            }
            Some(Action::PreviousOrPanLeft) => {
                self.handle_inspect_action(Some(if self.inspection_is_fitted() {
                    Action::PreviousImage
                } else {
                    Action::PanLeft
                }))
            }
            Some(Action::NextOrPanRight) => {
                self.handle_inspect_action(Some(if self.inspection_is_fitted() {
                    Action::NextImage
                } else {
                    Action::PanRight
                }))
            }
            Some(Action::PanUp) => {
                if let BrowserView::Inspect(state) = &mut self.view {
                    state.pan_up();
                }
            }
            Some(Action::PanDown) => {
                if let BrowserView::Inspect(state) = &mut self.view {
                    state.pan_down();
                }
            }
            Some(Action::CycleBackground) => self.background = self.background.next(),
            Some(Action::ToggleFilmstrip) => self.filmstrip = !self.filmstrip,
            Some(Action::ToggleHelp) => self.show_help = true,
            Some(Action::ToggleDebug) => self.debug_status = !self.debug_status,
            Some(Action::ToggleMark) => self.app.toggle_mark(),
            Some(Action::MarkRange) => self.app.mark_range(),
            Some(Action::ClearMarks) => self.app.clear_marks(),
            Some(Action::ToggleMarkedOnly) => self.app.toggle_marked_only(),
            Some(Action::CopyPath) => self.copy_paths(false),
            Some(Action::CopyRelativePath) => self.copy_paths(true),
            Some(Action::ConfirmSelection) if self.selection_mode => {
                self.confirmed = true;
                self.running = false;
            }
            _ => {}
        }
    }

    fn inspection_is_fitted(&self) -> bool {
        matches!(self.view, BrowserView::Inspect(state) if state.zoom == Zoom::Fit)
    }

    fn handle_compare_action(&mut self, action: Option<Action>) {
        match action {
            Some(Action::Quit) => self.running = false,
            Some(Action::CloseInspect) => self.view = BrowserView::Grid,
            Some(Action::PreviousImage) => self.move_compare_candidate(false),
            Some(Action::NextImage) => self.move_compare_candidate(true),
            Some(Action::PromoteCandidate) => self.promote_candidate(),
            Some(Action::SwitchComparePane) => {
                if let BrowserView::Compare(state) = &mut self.view {
                    state.active = match state.active {
                        ComparePane::Reference => ComparePane::Candidate,
                        ComparePane::Candidate => ComparePane::Reference,
                    };
                }
            }
            Some(Action::ToggleCompareSync) => {
                if let BrowserView::Compare(state) = &mut self.view {
                    state.toggle_sync();
                }
            }
            Some(Action::ToggleFitHundred) => self.mutate_compare_view(|view| {
                view.zoom = view.zoom.toggle_fit_hundred();
            }),
            Some(Action::ZoomIn) => self.mutate_compare_view(|view| {
                view.zoom = view.zoom.zoom_in();
            }),
            Some(Action::ZoomOut) => self.mutate_compare_view(|view| {
                view.zoom = view.zoom.zoom_out();
            }),
            Some(Action::PanLeft) => self.mutate_compare_view(ViewState::pan_left),
            Some(Action::PanRight) => self.mutate_compare_view(ViewState::pan_right),
            Some(Action::PanUp) => self.mutate_compare_view(ViewState::pan_up),
            Some(Action::PanDown) => self.mutate_compare_view(ViewState::pan_down),
            Some(Action::CycleBackground) => self.background = self.background.next(),
            Some(Action::ToggleMark) => {
                let id = match self.view {
                    BrowserView::Compare(CompareState {
                        reference_id,
                        active: ComparePane::Reference,
                        ..
                    }) => Some(reference_id),
                    BrowserView::Compare(CompareState {
                        active: ComparePane::Candidate,
                        ..
                    }) => self.app.selected_entry().map(|entry| entry.id),
                    _ => None,
                };
                if let Some(id) = id {
                    self.app.toggle_mark_id(id);
                    self.close_invalid_comparison();
                }
            }
            Some(Action::ClearMarks) => {
                self.app.clear_marks();
                self.close_invalid_comparison();
            }
            Some(Action::ToggleMarkedOnly) => {
                self.app.toggle_marked_only();
                self.close_invalid_comparison();
            }
            Some(Action::ToggleHelp) => self.show_help = true,
            Some(Action::ToggleDebug) => self.debug_status = !self.debug_status,
            Some(Action::ConfirmSelection) if self.selection_mode => {
                self.confirmed = true;
                self.running = false;
            }
            _ => {}
        }
    }

    fn mutate_compare_view(&mut self, mutation: impl FnOnce(&mut ViewState)) {
        if let BrowserView::Compare(state) = &mut self.view {
            state.mutate_view(mutation);
        }
    }

    fn move_compare_candidate(&mut self, forward: bool) {
        let BrowserView::Compare(state) = &mut self.view else {
            return;
        };
        let Some(position) = comparison_candidate_position(
            &self.app.filtered,
            self.app.selected,
            state.reference_id,
            forward,
        ) else {
            return;
        };
        self.app.selected = position;
        state.recenter_candidate();
        self.comparison_key = None;
    }

    fn promote_candidate(&mut self) {
        let BrowserView::Compare(state) = &mut self.view else {
            return;
        };
        let Some(candidate_id) = self.app.filtered.get(self.app.selected).copied() else {
            self.view = BrowserView::Grid;
            return;
        };
        state.reference_id = candidate_id;
        let Some(position) = comparison_candidate_position(
            &self.app.filtered,
            self.app.selected,
            state.reference_id,
            true,
        ) else {
            self.view = BrowserView::Grid;
            return;
        };
        self.app.selected = position;
        state.recenter_candidate();
        self.inspection_key = None;
        self.comparison_key = None;
    }

    fn close_invalid_comparison(&mut self) {
        let BrowserView::Compare(state) = self.view else {
            return;
        };
        let candidate = self.app.filtered.get(self.app.selected).copied();
        if self.app.filtered_position(state.reference_id).is_none()
            || candidate.is_none_or(|id| id == state.reference_id)
        {
            self.view = BrowserView::Grid;
        }
    }

    fn handle_search_key(&mut self, action: Option<Action>, key: KeyEvent) {
        match action {
            Some(Action::CancelSearch) => self.app.cancel_search(),
            Some(Action::CommitSearch) => self.app.commit_search(),
            Some(Action::DeleteSearchCharacter) => self.app.pop_search(),
            None => {
                if let KeyCode::Char(character) = key.code
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                {
                    self.app.push_search(character);
                }
            }
            _ => {}
        }
    }
}

const fn poll_interval(has_background_work: bool) -> Duration {
    if has_background_work {
        FRAME_INTERVAL
    } else {
        IDLE_INTERVAL
    }
}

fn comparison_candidate_position(
    filtered: &[EntryId],
    current: usize,
    reference_id: EntryId,
    forward: bool,
) -> Option<usize> {
    if filtered.len() < 2 {
        return None;
    }
    for offset in 1..=filtered.len() {
        let position = if forward {
            (current + offset) % filtered.len()
        } else {
            (current + filtered.len() - offset % filtered.len()) % filtered.len()
        };
        if filtered[position] != reference_id {
            return Some(position);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::{fs, time::SystemTime};

    use super::*;
    use crate::{
        app::SourceRevision,
        config::{CliOverrides, ConfigSource},
        inspection::Zoom,
    };

    fn browser_with_images() -> (Browser, PathBuf) {
        let nonce = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("red-table-browser-{}-{nonce}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let settings =
            RuntimeSettings::load(&ConfigSource::Disabled, &CliOverrides::default()).unwrap();
        let mut browser = Browser::new(
            root.clone(),
            Picker::halfblocks(),
            "Half 1x2/forced".into(),
            settings,
            false,
            None,
            KittySession::with_tmux(false),
        );
        for name in ["1-one.png", "2-two.png", "3-three.png"] {
            browser
                .app
                .add_path(root.join(name), SourceRevision::default());
        }
        browser.app.integrate_pending();
        browser.grid.columns = 2;
        browser.grid.rows = 1;
        (browser, root)
    }

    #[test]
    fn revision_monitoring_is_limited_to_the_active_working_set() {
        let (mut browser, root) = browser_with_images();
        for index in 3..10_000 {
            browser
                .app
                .add_path(root.join(format!("{index}.png")), SourceRevision::default());
        }
        browser.app.integrate_pending();
        browser.app.selected = 5000;
        browser.app.ensure_visible(2, 1);
        let checks = browser.revision_checks();
        assert!(checks.len() <= 2 * (1 + 2 * PREFETCH_ROWS));
        assert!(checks.iter().any(|check| check.id == EntryId(5000)));
        browser.handle_normal_action(Some(Action::OpenInspect));
        let checks = browser.revision_checks();
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].id, EntryId(5000));
        browser.handle_inspect_action(Some(Action::CloseInspect));
        browser.start_comparison();
        let checks = browser.revision_checks();
        assert_eq!(checks.len(), 2);
        assert_eq!(checks[0].id, EntryId(5000));
        assert_eq!(checks[1].id, EntryId(5001));
        fs::remove_dir_all(root).unwrap();
    }

    fn wait_for_browser(browser: &mut Browser, mut complete: impl FnMut(&mut Browser) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            browser.drain_background_work();
            browser.schedule_work();
            if complete(browser) {
                break;
            }
            assert!(Instant::now() < deadline, "background refresh timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn prepared_color(prepared: &crate::thumbnails::PreparedThumbnail) -> ratatui::style::Color {
        use crate::thumbnails::PreparedThumbnail;
        use ratatui::{Terminal, backend::TestBackend};
        let PreparedThumbnail::Standard(protocol) = prepared else {
            panic!("expected halfblocks");
        };
        let mut terminal = Terminal::new(TestBackend::new(8, 4)).unwrap();
        terminal
            .draw(|frame| {
                frame.render_widget(ratatui_image::Image::new(protocol), frame.area());
            })
            .unwrap();
        terminal.backend().buffer()[(4, 2)].fg
    }

    fn inspection_color(
        inspection: &Inspection,
        key: Option<InspectionKey>,
    ) -> Option<ratatui::style::Color> {
        match inspection.display(key?) {
            InspectionDisplay::Ready(prepared) => Some(prepared_color(prepared)),
            _ => None,
        }
    }

    #[test]
    fn created_and_deleted_files_update_the_collection_after_the_scan() {
        let (mut browser, root) = browser_with_images();
        for name in ["1-one.png", "2-two.png", "3-three.png"] {
            fs::write(root.join(name), b"image").unwrap();
        }
        wait_for_browser(&mut browser, |browser| browser.app.scan_done);
        fs::write(root.join("4-four.png"), b"image").unwrap();
        wait_for_browser(&mut browser, |browser| browser.app.filtered.len() == 4);

        // An open image stays until the grid is shown again.
        browser.handle_normal_action(Some(Action::OpenInspect));
        let open = browser.app.selected_entry().unwrap().id;
        fs::remove_file(root.join("1-one.png")).unwrap();
        wait_for_browser(&mut browser, |browser| !browser.deleted.is_empty());
        assert_eq!(browser.app.selected_entry().unwrap().id, open);
        browser.handle_inspect_action(Some(Action::CloseInspect));
        browser.drain_background_work();
        assert_eq!(browser.app.filtered.len(), 3);
        assert_eq!(browser.app.selected_entry().unwrap().label, "2-two.png");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn external_edits_reload_grid_inspection_and_both_comparison_panes() {
        use crate::thumbnails::ThumbnailDisplay;
        use image::{Rgb, RgbImage};
        use ratatui::{layout::Size, style::Color};

        let (mut browser, root) = browser_with_images();
        // Isolate this test's known entries from the concurrent startup scanner.
        browser.app.scan_done = true;
        let paths = [root.join("1-one.png"), root.join("2-two.png")];
        let save = |path: &std::path::Path, color, seconds| {
            RgbImage::from_pixel(16, 16, Rgb(color)).save(path).unwrap();
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds))
                .unwrap();
        };
        save(&paths[0], [255, 0, 0], 42);
        save(&paths[1], [255, 0, 0], 42);
        for path in &paths {
            browser
                .app
                .add_path(path.clone(), scan::revision_for(path).unwrap());
        }
        browser.app.filtered.truncate(2);
        browser.grid.image_size = Size::new(8, 4);
        browser.inspection_size = Size::new(8, 4);
        browser.comparison_size = Size::new(8, 4);
        browser.app.toggle_mark();
        let grid_color = |browser: &mut Browser| {
            let entry = browser.app.selected_entry().unwrap();
            let key = ThumbnailKey {
                entry_id: entry.id,
                revision: entry.revision,
                size: browser.grid.image_size,
                quality: browser.thumbnail_quality,
            };
            match browser.thumbnails.display(key) {
                ThumbnailDisplay::Ready(prepared) => Some(prepared_color(prepared)),
                _ => None,
            }
        };
        wait_for_browser(&mut browser, |browser| {
            grid_color(browser) == Some(Color::Rgb(255, 0, 0))
        });
        browser.handle_normal_action(Some(Action::OpenInspect));
        wait_for_browser(&mut browser, |browser| {
            inspection_color(&browser.inspection, browser.inspection_key)
                == Some(Color::Rgb(255, 0, 0))
        });
        browser.handle_inspect_action(Some(Action::ZoomIn));
        let view_before = format!("{:?}", browser.view);
        save(&paths[0], [0, 0, 255], 43);
        let poll_at = Instant::now();
        browser.next_revision_check = poll_at;
        browser.schedule_revision_check(poll_at);
        assert_eq!(browser.next_revision_check, poll_at + REVISION_INTERVAL);
        wait_for_browser(&mut browser, |browser| {
            inspection_color(&browser.inspection, browser.inspection_key)
                == Some(Color::Rgb(0, 0, 255))
        });
        assert_eq!(format!("{:?}", browser.view), view_before);
        assert!(browser.app.is_marked(EntryId(0)));
        assert_eq!(browser.app.selected_entry().unwrap().id, EntryId(0));
        browser.handle_inspect_action(Some(Action::CloseInspect));
        wait_for_browser(&mut browser, |browser| {
            grid_color(browser) == Some(Color::Rgb(0, 0, 255))
        });

        browser.start_comparison();
        wait_for_browser(&mut browser, |browser| {
            inspection_color(&browser.inspection, browser.inspection_key)
                == Some(Color::Rgb(0, 0, 255))
                && inspection_color(&browser.comparison_inspection, browser.comparison_key)
                    == Some(Color::Rgb(255, 0, 0))
        });
        let comparison_before = format!("{:?}", browser.view);
        save(&paths[0], [0, 255, 0], 44);
        fs::write(&paths[1], b"partially saved PNG").unwrap();
        browser.schedule_revision_check(poll_at + REVISION_INTERVAL);
        wait_for_browser(&mut browser, |browser| {
            inspection_color(&browser.inspection, browser.inspection_key)
                == Some(Color::Rgb(0, 255, 0))
                && matches!(
                    browser
                        .comparison_key
                        .map(|key| browser.comparison_inspection.display(key)),
                    Some(InspectionDisplay::Error(_))
                )
        });
        save(&paths[1], [255, 255, 0], 45);
        browser.schedule_revision_check(poll_at + REVISION_INTERVAL * 2);
        wait_for_browser(&mut browser, |browser| {
            inspection_color(&browser.comparison_inspection, browser.comparison_key)
                == Some(Color::Rgb(255, 255, 0))
        });
        assert_eq!(format!("{:?}", browser.view), comparison_before);
        assert!(browser.app.is_marked(EntryId(0)));
        assert_eq!(browser.app.selected_entry().unwrap().id, EntryId(1));
        drop(browser);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn image_startup_keeps_focus_when_the_parent_scan_finishes_and_escape_returns_to_grid() {
        use crate::thumbnails::ThumbnailDisplay;
        use ratatui::{layout::Size, style::Color};

        let (old_browser, root) = browser_with_images();
        drop(old_browser);
        for name in ["1-one.png", "3-three.png"] {
            fs::write(root.join(name), b"decode stays asynchronous").unwrap();
        }
        let image = root.join("2-two.SVG");
        fs::write(
            &image,
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8">
                <rect width="8" height="8" fill="red"/>
            </svg>"#,
        )
        .unwrap();
        let target = StartupTarget::resolve(&image).unwrap();
        assert_eq!(target.root, root.canonicalize().unwrap());
        let mut browser = Browser::new(
            target.root,
            Picker::halfblocks(),
            "Half 1x2/forced".into(),
            RuntimeSettings::load(&ConfigSource::Disabled, &CliOverrides::default()).unwrap(),
            true,
            None,
            KittySession::with_tmux(false),
        );
        let (path, revision) = target.image.unwrap();
        browser.open_startup_image(path.clone(), revision);
        assert!(matches!(browser.view, BrowserView::Inspect(_)));
        assert_eq!(browser.app.entries.len(), 1);
        assert_eq!(browser.app.selected_entry().unwrap().path.as_ref(), path);

        // Capture the real scanner's complete batch with a bounded timeout,
        // then replay it deterministically through the normal background drain.
        let (sender, receiver) = mpsc::sync_channel(8);
        let mut scanned_svg = false;
        loop {
            let event = browser
                .scanner
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            if let ScanEvent::Found(entries) = &event {
                scanned_svg |= entries.iter().any(|(found, _)| found == &path);
            }
            let done = matches!(event, ScanEvent::Done);
            sender.send(event).unwrap();
            if done {
                break;
            }
        }
        assert!(scanned_svg);
        browser.scanner = receiver;
        // One drain may stop at its time budget before it reaches the end.
        wait_for_browser(&mut browser, |browser| browser.app.scan_done);
        assert_eq!(browser.app.entries.len(), 3);
        assert_eq!(browser.app.selected_entry().unwrap().path.as_ref(), path);
        browser.inspection_size = Size::new(8, 4);
        wait_for_browser(&mut browser, |browser| {
            match browser.inspection.display(browser.inspection_key.unwrap()) {
                InspectionDisplay::Loading => false,
                InspectionDisplay::Ready(prepared) => {
                    assert_eq!(prepared_color(prepared), Color::Rgb(255, 0, 0));
                    true
                }
                InspectionDisplay::Error(error) => panic!("SVG inspection failed: {error}"),
            }
        });
        browser.handle_inspect_action(Some(Action::CloseInspect));
        assert!(matches!(browser.view, BrowserView::Grid));
        assert_eq!(browser.app.selected_entry().unwrap().path.as_ref(), path);
        browser.grid.columns = 2;
        browser.grid.rows = 1;
        browser.grid.image_size = Size::new(8, 4);
        let entry = browser.app.selected_entry().unwrap();
        let key = ThumbnailKey {
            entry_id: entry.id,
            revision: entry.revision,
            size: browser.grid.image_size,
            quality: browser.thumbnail_quality,
        };
        wait_for_browser(&mut browser, |browser| {
            match browser.thumbnails.display(key) {
                ThumbnailDisplay::Ready(prepared) => {
                    assert_eq!(prepared_color(prepared), Color::Rgb(255, 0, 0));
                    true
                }
                ThumbnailDisplay::Error(error) => panic!("SVG thumbnail failed: {error}"),
                _ => false,
            }
        });
        browser.handle_normal_action(Some(Action::MoveRight));
        assert_ne!(browser.app.selected_entry().unwrap().path.as_ref(), path);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn startup_resolves_directories_and_rejects_missing_or_unsupported_paths() {
        let (browser, root) = browser_with_images();
        let target = StartupTarget::resolve(&root).unwrap();
        assert_eq!(target.root, root.canonicalize().unwrap());
        assert!(target.image.is_none());
        assert!(StartupTarget::resolve(&root.join("missing.png")).is_err());
        let text = root.join("notes.txt");
        fs::write(&text, "not an image").unwrap();
        let error = StartupTarget::resolve(&text).err().unwrap();
        assert!(
            error
                .to_string()
                .contains("not a supported image or directory")
        );
        drop(browser);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn startup_canonicalizes_image_symlinks_and_accepts_non_utf8_names() {
        use std::os::unix::{ffi::OsStringExt, fs::symlink};
        let (browser, root) = browser_with_images();
        let image = root.join(std::ffi::OsString::from_vec(b"photo-\xff.PNG".to_vec()));
        fs::write(&image, b"image").unwrap();
        let link = root.join("shortcut.png");
        symlink(&image, &link).unwrap();
        let target = StartupTarget::resolve(&link).unwrap();
        assert_eq!(target.image.unwrap().0, image.canonicalize().unwrap());
        assert_eq!(target.root, root.canonicalize().unwrap());
        drop(browser);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn scan_completion_keeps_discovery_order_until_the_user_sorts() {
        let (mut browser, root) = browser_with_images();
        let original = browser.app.filtered.clone();
        let focused = browser.app.selected_entry().unwrap().id;
        let (sender, receiver) = mpsc::sync_channel(2);
        browser.scanner = receiver;
        sender
            .send(ScanEvent::Found(vec![(
                root.join("0-late.png"),
                SourceRevision::default(),
            )]))
            .unwrap();
        sender.send(ScanEvent::Done).unwrap();
        // One drain may stop at its time budget before it reaches the end.
        wait_for_browser(&mut browser, |browser| browser.app.scan_done);
        assert!(browser.app.filtered.starts_with(&original));
        let sort_key = Event::Key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE));
        assert!(browser.handle_event(sort_key.clone()));
        assert_eq!(
            browser.app.entry(browser.app.filtered[0]).unwrap().label,
            "0-late.png"
        );
        assert_eq!(browser.app.selected_entry().unwrap().id, focused);
        assert!(browser.handle_event(sort_key));
        assert!(browser.app.filtered.starts_with(&original));
        assert_eq!(browser.app.selected_entry().unwrap().id, focused);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn inspection_round_trip_preserves_grid_focus_and_scroll() {
        let (mut browser, root) = browser_with_images();
        browser.app.selected = 2;
        browser.app.row_offset = 1;
        browser.handle_normal_action(Some(Action::OpenInspect));
        assert!(matches!(browser.view, BrowserView::Inspect(_)));
        browser.handle_inspect_action(Some(Action::CloseInspect));
        assert!(matches!(browser.view, BrowserView::Grid));
        assert_eq!((browser.app.selected, browser.app.row_offset), (2, 1));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn repeated_escape_after_inspection_returns_to_a_running_grid() {
        let (mut browser, root) = browser_with_images();
        let key = |code| {
            Event::Key(KeyEvent {
                code,
                modifiers: KeyModifiers::NONE,
                kind: KeyEventKind::Press,
                state: crossterm::event::KeyEventState::NONE,
            })
        };

        assert!(browser.handle_event(key(KeyCode::Enter)));
        assert!(matches!(browser.view, BrowserView::Inspect(_)));
        assert!(browser.handle_event(key(KeyCode::Esc)));
        assert!(matches!(browser.view, BrowserView::Grid));
        assert!(browser.handle_event(key(KeyCode::Esc)));
        assert!(matches!(browser.view, BrowserView::Grid));
        assert!(browser.running);

        assert!(!browser.handle_event(key(KeyCode::Char('q'))));
        assert!(!browser.running);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn inspection_navigation_retains_zoom_and_recenters() {
        let (mut browser, root) = browser_with_images();
        browser.app.selected = 1;
        browser.view = BrowserView::Inspect(ViewState {
            zoom: Zoom::Percent(200),
            center_x: 9_000,
            center_y: 1_000,
        });
        browser.handle_inspect_action(Some(Action::NextImage));
        assert_eq!(browser.app.selected, 2);
        let BrowserView::Inspect(state) = browser.view else {
            panic!("inspection must stay active");
        };
        assert_eq!(state.zoom, Zoom::Percent(200));
        assert_eq!((state.center_x, state.center_y), (5_000, 5_000));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn page_keys_follow_the_filtered_grid_order_in_detail_views() {
        let (mut browser, root) = browser_with_images();
        let key = |code| {
            Event::Key(KeyEvent {
                code,
                modifiers: KeyModifiers::NONE,
                kind: KeyEventKind::Press,
                state: crossterm::event::KeyEventState::NONE,
            })
        };
        let selected = |browser: &Browser| browser.app.selected_entry().unwrap().id;

        browser.app.push_search('t');
        assert_eq!(browser.app.filtered, [EntryId(1), EntryId(2)]);
        browser.app.selected = 0;
        assert!(browser.handle_event(key(KeyCode::Enter)));
        assert!(matches!(browser.view, BrowserView::Inspect(_)));

        assert!(browser.handle_event(key(KeyCode::PageDown)));
        assert_eq!(selected(&browser), EntryId(2));
        assert!(browser.handle_event(key(KeyCode::PageDown)));
        assert_eq!(selected(&browser), EntryId(2), "no wrap at the end");
        assert!(browser.handle_event(key(KeyCode::PageUp)));
        assert_eq!(selected(&browser), EntryId(1));
        assert!(browser.handle_event(key(KeyCode::Char('n'))));
        assert_eq!(selected(&browser), EntryId(2));
        assert!(matches!(browser.view, BrowserView::Inspect(_)));

        browser.app.pop_search();
        browser.app.selected = 0;
        browser.view = BrowserView::Grid;
        browser.start_comparison();
        assert_eq!(selected(&browser), EntryId(1));
        assert!(browser.handle_event(key(KeyCode::PageDown)));
        assert_eq!(selected(&browser), EntryId(2));
        assert!(browser.handle_event(key(KeyCode::PageUp)));
        assert_eq!(selected(&browser), EntryId(1));
        assert!(matches!(browser.view, BrowserView::Compare(_)));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn arrows_browse_at_fit_and_pan_when_zoomed_while_h_and_l_always_pan() {
        let (mut browser, root) = browser_with_images();
        let key = |code| {
            Event::Key(KeyEvent {
                code,
                modifiers: KeyModifiers::NONE,
                kind: KeyEventKind::Press,
                state: crossterm::event::KeyEventState::NONE,
            })
        };
        let view = |browser: &Browser| match browser.view {
            BrowserView::Inspect(state) => state,
            _ => panic!("inspection must stay active"),
        };
        browser.app.selected = 0;
        browser.view = BrowserView::Inspect(ViewState::default());

        assert!(browser.handle_event(key(KeyCode::Right)));
        assert_eq!(browser.app.selected, 1);
        assert!(browser.handle_event(key(KeyCode::Left)));
        assert_eq!(browser.app.selected, 0);
        assert!(browser.handle_event(key(KeyCode::Left)));
        assert_eq!(browser.app.selected, 0, "no wrap at the start");
        assert!(browser.handle_event(key(KeyCode::Char('l'))));
        assert_eq!(browser.app.selected, 0, "l pans even at fit");
        assert!(view(&browser).center_x > 5_000);

        browser.view = BrowserView::Inspect(ViewState {
            zoom: Zoom::Percent(200),
            ..ViewState::default()
        });
        assert!(browser.handle_event(key(KeyCode::Right)));
        assert_eq!(browser.app.selected, 0, "zoomed arrows pan");
        assert!(view(&browser).center_x > 5_000);
        assert!(browser.handle_event(key(KeyCode::Left)));
        assert!(browser.handle_event(key(KeyCode::Left)));
        assert!(view(&browser).center_x < 5_000);
        assert_eq!(browser.app.selected, 0);
        fs::remove_dir_all(root).unwrap();
    }

    /// Writes the pending clipboard sequence and returns the text it carries.
    fn clipboard_text(browser: &mut Browser) -> Option<String> {
        let mut output = Vec::new();
        browser.write_pending_clipboard(&mut output).unwrap();
        if output.is_empty() {
            return None;
        }
        let sequence = String::from_utf8(output).unwrap();
        let payload = sequence
            .strip_prefix("\x1b]52;c;")
            .and_then(|rest| rest.strip_suffix("\x1b\\"))
            .expect("one complete OSC 52 sequence");
        Some(String::from_utf8(base64_simd::STANDARD.decode_to_vec(payload).unwrap()).unwrap())
    }

    #[test]
    fn copy_keys_send_marked_or_focused_paths_and_show_a_notice() {
        let (mut browser, root) = browser_with_images();
        let key = |code, modifiers| {
            Event::Key(KeyEvent {
                code,
                modifiers,
                kind: KeyEventKind::Press,
                state: crossterm::event::KeyEventState::NONE,
            })
        };
        let absolute = |name: &str| root.join(name).to_string_lossy().into_owned();
        browser.app.selected = 1;

        assert!(browser.handle_event(key(KeyCode::Char('y'), KeyModifiers::NONE)));
        assert_eq!(clipboard_text(&mut browser), Some(absolute("2-two.png")));
        assert_eq!(
            browser.notice.as_deref(),
            Some("sent the absolute path to the terminal clipboard")
        );
        assert_eq!(clipboard_text(&mut browser), None, "written exactly once");

        assert!(browser.handle_event(key(KeyCode::Char('Y'), KeyModifiers::SHIFT)));
        assert_eq!(clipboard_text(&mut browser), Some("2-two.png".into()));

        // Marks take precedence over focus, in mark order, also in inspection.
        browser.app.toggle_mark_id(EntryId(2));
        browser.app.toggle_mark_id(EntryId(0));
        browser.view = BrowserView::Inspect(ViewState::default());
        assert!(browser.handle_event(key(KeyCode::Char('Y'), KeyModifiers::SHIFT)));
        assert_eq!(
            clipboard_text(&mut browser),
            Some("3-three.png\n1-one.png".into())
        );
        assert_eq!(
            browser.notice.as_deref(),
            Some("sent 2 relative paths to the terminal clipboard")
        );
        assert!(browser.handle_event(key(KeyCode::Char('y'), KeyModifiers::NONE)));
        assert_eq!(
            clipboard_text(&mut browser),
            Some(format!(
                "{}\n{}",
                absolute("3-three.png"),
                absolute("1-one.png")
            ))
        );

        assert!(browser.handle_event(key(KeyCode::Char('b'), KeyModifiers::NONE)));
        assert!(browser.notice.is_none(), "the next key clears the notice");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn copy_refuses_empty_and_oversized_selections_without_writing() {
        let (mut browser, root) = browser_with_images();
        let long_name = "x".repeat(200);
        for index in 0..400 {
            let id = browser.app.add_path(
                root.join(format!("{long_name}-{index}.png")),
                SourceRevision::default(),
            );
            browser.app.integrate_pending();
            browser.app.toggle_mark_id(id);
        }
        browser.copy_paths(false);
        assert_eq!(clipboard_text(&mut browser), None);
        assert!(
            browser
                .notice
                .as_deref()
                .is_some_and(|notice| notice.starts_with("400 paths exceed the 64 KiB")),
            "{:?}",
            browser.notice
        );

        browser.app.clear_marks();
        browser.app.push_search('#');
        assert!(browser.app.filtered.is_empty());
        browser.copy_paths(true);
        assert_eq!(clipboard_text(&mut browser), None);
        assert_eq!(browser.notice.as_deref(), Some("nothing to copy"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn notices_replace_the_key_hints_in_grid_and_inspection() {
        use ratatui::{Terminal, backend::TestBackend};

        let (mut browser, root) = browser_with_images();
        browser.notice = Some("sent the absolute path to the terminal clipboard".into());
        let mut terminal = Terminal::new(TestBackend::new(80, 30)).unwrap();
        let mut last_line = |browser: &mut Browser, inspect: bool| {
            terminal
                .draw(|frame| {
                    if inspect {
                        ui::render_inspection(
                            frame,
                            &browser.app,
                            &mut browser.thumbnails,
                            InspectionOptions {
                                display: InspectionDisplay::Loading,
                                state: ViewState::default(),
                                background: browser.background,
                                bindings: &browser.bindings,
                                show_help: false,
                                debug_status: false,
                                protocol_name: "test",
                                selection_mode: false,
                                filmstrip: false,
                                thumbnail_quality: browser.thumbnail_quality,
                                notice: browser.notice.as_deref(),
                            },
                        );
                    } else {
                        ui::render_grid(
                            frame,
                            &mut browser.app,
                            &mut browser.thumbnails,
                            RenderOptions {
                                protocol_name: "test",
                                thumbnail_size: browser.thumbnail_size,
                                thumbnail_quality: browser.thumbnail_quality,
                                bindings: &browser.bindings,
                                show_help: false,
                                debug_status: false,
                                selection_mode: false,
                                notice: browser.notice.as_deref(),
                            },
                        );
                    }
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            (0..80)
                .map(|x| buffer[(x, 29)].symbol().to_owned())
                .collect::<String>()
        };
        for inspect in [false, true] {
            let line = last_line(&mut browser, inspect);
            assert!(line.contains("sent the absolute path"), "{line}");
        }
        browser.notice = None;
        assert!(last_line(&mut browser, false).contains("help"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn filmstrip_schedules_strip_thumbnails_and_toggles_off() {
        use ratatui::{
            Terminal, TerminalOptions, Viewport, backend::CrosstermBackend, layout::Rect,
        };

        let (mut browser, root) = browser_with_images();
        let terminal_with = |width, height| {
            Terminal::with_options(
                CrosstermBackend::new(Box::new(io::sink()) as Box<dyn io::Write + Send>),
                TerminalOptions {
                    viewport: Viewport::Fixed(Rect::new(0, 0, width, height)),
                },
            )
            .unwrap()
        };
        let mut terminal = terminal_with(80, 40);
        browser.app.selected = 1;
        browser.view = BrowserView::Inspect(ViewState::default());

        browser.render_frame(&mut terminal).unwrap();
        let filmstrip = browser.filmstrip_layout.expect("strip fits in 80x40");
        let with_strip = browser.inspection_size;
        assert!(browser.schedule_work());
        assert_eq!(
            browser.thumbnails.pending_count(),
            3,
            "all three strip cells"
        );
        assert_eq!(browser.viewport_size, filmstrip.image_size);
        assert!(!browser.schedule_work(), "unchanged strip requests nothing");

        browser.handle_inspect_action(Some(Action::ToggleFilmstrip));
        browser.render_frame(&mut terminal).unwrap();
        assert!(browser.filmstrip_layout.is_none());
        assert!(browser.inspection_size.height > with_strip.height);

        browser.handle_inspect_action(Some(Action::ToggleFilmstrip));
        let mut small = terminal_with(80, 20);
        browser.render_frame(&mut small).unwrap();
        assert!(
            browser.filmstrip_layout.is_none(),
            "small terminals keep the image-only layout"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn filmstrip_prefetches_beyond_the_visible_window_after_visible_cells() {
        let (mut browser, root) = browser_with_images();
        for index in 3..20 {
            browser
                .app
                .add_path(root.join(format!("{index}.png")), SourceRevision::default());
        }
        browser.app.integrate_pending();
        browser.app.selected = 10;
        let filmstrip = ui::FilmstripLayout::new_for_test(ratatui::layout::Rect::new(0, 0, 42, 7));
        let ids = browser.filmstrip_ids(filmstrip);
        let positions = ids
            .iter()
            .map(|id| browser.app.filtered_position(*id).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(positions, [9, 10, 11, 12, 13, 8, 7]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn inspection_returns_to_the_grid_when_the_filter_becomes_empty() {
        let (mut browser, root) = browser_with_images();
        browser.app.selected = 0;
        browser.view = BrowserView::Inspect(ViewState::default());
        browser.handle_inspect_action(Some(Action::ToggleMarkedOnly));
        assert!(browser.app.filtered.is_empty());
        assert!(
            browser.schedule_work(),
            "leaving inspection needs a repaint"
        );
        assert!(matches!(browser.view, BrowserView::Grid));
        assert!(browser.inspection_key.is_none());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn marking_in_inspection_is_visible_to_the_grid() {
        let (mut browser, root) = browser_with_images();
        browser.app.selected = 1;
        browser.view = BrowserView::Inspect(ViewState::default());
        browser.handle_inspect_action(Some(Action::ToggleMark));
        assert!(browser.app.is_marked(EntryId(1)));
        browser.handle_inspect_action(Some(Action::CloseInspect));
        assert!(matches!(browser.view, BrowserView::Grid));
        assert!(browser.app.is_marked(EntryId(1)));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn selection_confirmation_and_cancellation_are_distinct_outcomes() {
        let (mut confirmed, confirmed_root) = browser_with_images();
        confirmed.selection_mode = true;
        confirmed.handle_normal_action(Some(Action::ToggleMark));
        confirmed.handle_normal_action(Some(Action::ConfirmSelection));
        assert!(confirmed.confirmed);
        assert!(!confirmed.running);
        let BrowseOutcome::Selection(paths) = confirmed.finish() else {
            panic!("confirmation must produce a selection");
        };
        assert_eq!(paths, vec![confirmed_root.join("1-one.png")]);

        let (mut cancelled, cancelled_root) = browser_with_images();
        cancelled.selection_mode = true;
        cancelled.handle_normal_action(Some(Action::Quit));
        assert!(matches!(cancelled.finish(), BrowseOutcome::Cancelled));
        fs::remove_dir_all(confirmed_root).unwrap();
        fs::remove_dir_all(cancelled_root).unwrap();
    }

    #[test]
    fn comparison_pins_reference_and_skips_it_during_candidate_navigation() {
        let (mut browser, root) = browser_with_images();
        browser.app.selected = 0;
        browser.start_comparison();
        let BrowserView::Compare(state) = browser.view else {
            panic!("comparison must open with two or more images");
        };
        assert_eq!(state.reference_id, EntryId(0));
        assert_eq!(browser.app.selected_entry().unwrap().id, EntryId(1));

        browser.move_compare_candidate(true);
        assert_eq!(browser.app.selected_entry().unwrap().id, EntryId(2));
        browser.move_compare_candidate(true);
        assert_eq!(browser.app.selected_entry().unwrap().id, EntryId(1));
        browser.move_compare_candidate(false);
        assert_eq!(browser.app.selected_entry().unwrap().id, EntryId(2));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn comparison_from_end_falls_back_and_promotion_advances() {
        let (mut browser, root) = browser_with_images();
        browser.app.selected = 2;
        browser.start_comparison();
        let BrowserView::Compare(state) = browser.view else {
            panic!("comparison must open");
        };
        assert_eq!(state.reference_id, EntryId(2));
        assert_eq!(browser.app.selected_entry().unwrap().id, EntryId(1));

        browser.promote_candidate();
        let BrowserView::Compare(state) = browser.view else {
            panic!("comparison must remain open after promotion");
        };
        assert_eq!(state.reference_id, EntryId(1));
        assert_eq!(browser.app.selected_entry().unwrap().id, EntryId(2));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn two_image_promotion_swaps_reference_and_candidate() {
        let (mut browser, root) = browser_with_images();
        browser.app.filtered.truncate(2);
        browser.start_comparison();
        browser.promote_candidate();
        let BrowserView::Compare(state) = browser.view else {
            panic!("two-image comparison must remain open");
        };
        assert_eq!(state.reference_id, EntryId(1));
        assert_eq!(browser.app.selected_entry().unwrap().id, EntryId(0));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn comparison_sync_and_active_pane_control_geometry_and_marks() {
        let (mut browser, root) = browser_with_images();
        browser.start_comparison();
        browser.handle_compare_action(Some(Action::ZoomIn));
        let BrowserView::Compare(state) = browser.view else {
            panic!("comparison must stay open");
        };
        assert_eq!(state.reference_view.zoom, Zoom::Percent(100));
        assert_eq!(state.candidate_view.zoom, Zoom::Percent(100));

        browser.handle_compare_action(Some(Action::ToggleMark));
        assert!(browser.app.is_marked(EntryId(0)));
        browser.handle_compare_action(Some(Action::ToggleCompareSync));
        browser.handle_compare_action(Some(Action::SwitchComparePane));
        browser.handle_compare_action(Some(Action::ZoomIn));
        browser.handle_compare_action(Some(Action::ToggleMark));
        let BrowserView::Compare(state) = browser.view else {
            panic!("comparison must stay open");
        };
        assert!(!state.synchronized);
        assert_eq!(state.reference_view.zoom, Zoom::Percent(100));
        assert_eq!(state.candidate_view.zoom, Zoom::Percent(200));
        assert!(browser.app.is_marked(EntryId(1)));

        browser.handle_compare_action(Some(Action::CloseInspect));
        assert!(matches!(browser.view, BrowserView::Grid));
        assert_eq!(browser.app.selected_entry().unwrap().id, EntryId(1));
        assert_eq!(browser.app.marked_count(), 2);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn closing_the_browser_deletes_only_transmitted_kitty_images() {
        use image::DynamicImage;
        use ratatui::{Terminal, backend::TestBackend, layout::Size};

        use crate::{
            kitty::{KittyImage, KittyProtocol},
            thumbnails::{PreparedThumbnail, ThumbnailKey},
        };

        let (mut browser, root) = browser_with_images();
        let session = browser.kitty_session.clone();
        let key = |entry_id| ThumbnailKey {
            entry_id: EntryId(entry_id),
            revision: SourceRevision::default(),
            size: Size::new(1, 1),
            quality: "7".parse().unwrap(),
        };
        let transmitted = KittyProtocol::new(
            DynamicImage::new_rgba8(1, 1),
            Size::new(1, 1),
            session.clone(),
        )
        .unwrap();
        let mut terminal = Terminal::new(TestBackend::new(1, 1)).unwrap();
        terminal
            .draw(|frame| frame.render_widget(KittyImage::new(&transmitted), frame.area()))
            .unwrap();
        let transmitted_id = transmitted.id();
        browser
            .thumbnails
            .insert(key(0), PreparedThumbnail::Kitty(transmitted));
        let never_sent = KittyProtocol::new(
            DynamicImage::new_rgba8(1, 1),
            Size::new(1, 1),
            session.clone(),
        )
        .unwrap();
        let never_sent_id = never_sent.id();
        browser
            .thumbnails
            .insert(key(1), PreparedThumbnail::Kitty(never_sent));

        let mut output = Vec::new();
        assert!(matches!(
            close(browser, &session, &mut output).unwrap(),
            BrowseOutcome::Completed
        ));
        let output = String::from_utf8(output).unwrap();
        assert_eq!(output.matches("a=d,d=I,i=").count(), 1);
        assert!(output.contains(&format!("a=d,d=I,i={transmitted_id}")));
        assert!(!output.contains(&format!("i={never_sent_id}")));
        assert!(!session.has_pending_cleanup());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn frames_that_transmit_kitty_images_schedule_delayed_repaint_nudges() {
        use std::sync::{Arc, Mutex};

        use image::DynamicImage;
        use ratatui::{
            Terminal, TerminalOptions, Viewport, backend::CrosstermBackend, layout::Rect,
        };

        use crate::{kitty::KittyProtocol, thumbnails::PreparedThumbnail, ui::GridLayout};

        #[derive(Clone)]
        struct SharedWriter(Arc<Mutex<Vec<u8>>>);
        impl io::Write for SharedWriter {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let (mut browser, root) = browser_with_images();
        browser.app.scan_done = true;
        assert!(!browser.has_background_work());
        let output = SharedWriter(Arc::new(Mutex::new(Vec::new())));
        let backend = CrosstermBackend::new(Box::new(output.clone()) as Box<dyn io::Write + Send>);
        let area = Rect::new(0, 0, 40, 20);
        let mut terminal = Terminal::with_options(
            backend,
            TerminalOptions {
                viewport: Viewport::Fixed(area),
            },
        )
        .unwrap();
        let transmitted = |output: &SharedWriter| {
            String::from_utf8_lossy(&output.0.lock().unwrap()).contains("a=T,U=1")
        };
        let start = Instant::now();

        browser.render_frame_at(&mut terminal, start).unwrap();
        assert!(!transmitted(&output));
        assert!(
            browser.repaint_nudges.is_empty(),
            "no transmission, no nudge"
        );
        assert_eq!(
            browser.poll_wait(start),
            poll_interval(browser.has_background_work())
        );

        let image_size = GridLayout::new_for_test(area, DEFAULT_THUMBNAIL_SIZE).image_size;
        let entry = browser.app.selected_entry().unwrap();
        let key = ThumbnailKey {
            entry_id: entry.id,
            revision: entry.revision,
            size: image_size,
            quality: browser.thumbnail_quality,
        };
        let protocol = KittyProtocol::new(
            DynamicImage::new_rgba8(2, 2),
            image_size,
            browser.kitty_session.clone(),
        )
        .unwrap();
        browser
            .thumbnails
            .insert(key, PreparedThumbnail::Kitty(protocol));
        output.0.lock().unwrap().clear();
        browser.render_frame_at(&mut terminal, start).unwrap();
        assert!(
            transmitted(&output),
            "the frame must transmit the inserted image"
        );
        assert_eq!(
            browser.repaint_nudges,
            REPAINT_NUDGE_DELAYS.map(|delay| start + delay).to_vec()
        );
        assert_eq!(browser.poll_wait(start), REPAINT_NUDGE_DELAYS[0]);

        let mut nudges = Vec::new();
        assert_eq!(
            browser
                .write_due_repaint_nudges(&mut nudges, start + Duration::from_millis(10))
                .unwrap(),
            0
        );
        assert!(
            nudges.is_empty(),
            "nothing is written before the first delay"
        );
        assert_eq!(
            browser
                .write_due_repaint_nudges(&mut nudges, start + REPAINT_NUDGE_DELAYS[0])
                .unwrap(),
            1
        );
        assert_eq!(nudges, b"\x1b[?25l");
        assert_eq!(browser.repaint_nudges.len(), 1);
        assert_eq!(
            browser.poll_wait(start + REPAINT_NUDGE_DELAYS[0]),
            REPAINT_NUDGE_DELAYS[1] - REPAINT_NUDGE_DELAYS[0]
        );
        assert_eq!(
            browser
                .write_due_repaint_nudges(&mut nudges, start + Duration::from_secs(5))
                .unwrap(),
            1
        );
        assert!(browser.repaint_nudges.is_empty());

        output.0.lock().unwrap().clear();
        browser.render_frame_at(&mut terminal, start).unwrap();
        assert!(
            !transmitted(&output),
            "placeholder-only frames do not retransmit"
        );
        assert!(browser.repaint_nudges.is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn idle_loop_polls_slowly_only_without_background_work() {
        assert_eq!(poll_interval(true), FRAME_INTERVAL);
        assert_eq!(poll_interval(false), IDLE_INTERVAL);
        assert!(IDLE_INTERVAL > FRAME_INTERVAL);

        let (mut browser, root) = browser_with_images();
        assert!(browser.has_background_work(), "the scan is still running");
        browser.app.scan_done = true;
        assert!(!browser.has_background_work());

        browser.view = BrowserView::Inspect(ViewState::default());
        browser.inspection_size = ratatui::layout::Size::new(8, 4);
        assert!(browser.schedule_inspection(ViewState::default()));
        assert!(
            browser.has_background_work(),
            "an inspection request is pending"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn comparison_requires_two_visible_images() {
        let (mut browser, root) = browser_with_images();
        browser.app.start_search();
        for character in "one".chars() {
            browser.app.push_search(character);
        }
        browser.app.commit_search();
        browser.start_comparison();
        assert!(matches!(browser.view, BrowserView::Grid));
        fs::remove_dir_all(root).unwrap();
    }
}
