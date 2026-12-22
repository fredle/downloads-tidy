//! The app itself: folder picker, rules editor, dry-run preview, undo, and
//! the optional scheduled run. The footer with the auto-update toggle and
//! version is required on every factory app.

use crate::i18n::{Lang, Strings, fill};
use crate::rules::{self, Action, Dest, Plan, Rule};
use crate::tidy::{self, Problem, RunLog};
use eframe::egui;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};
use tray_icon::menu::{Menu, MenuEvent, MenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

const ID_SHOW: &str = "tray-show";
const ID_QUIT: &str = "tray-quit";

/// The tray icon: the scheduled run keeps going from here when the window is
/// closed while "tidy automatically" is on.
struct Tray {
    _icon: TrayIcon,
    show_item: MenuItem,
    quit_item: MenuItem,
}

const WIDTH: f32 = 720.0;
const HEIGHT: f32 = 560.0;

pub fn run(_args: Vec<String>) -> eframe::Result<()> {
    let viewport = egui::ViewportBuilder::default()
        .with_title("Downloads Tidy")
        .with_inner_size([WIDTH, HEIGHT])
        .with_min_inner_size([520.0, 380.0]);
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    eframe::run_native(
        "Downloads Tidy",
        options,
        Box::new(|cc| Ok(Box::new(App::new(&cc.egui_ctx)))),
    )
}

#[derive(PartialEq, Clone, Copy)]
enum Tab {
    Preview,
    Rules,
    Undo,
    Schedule,
}

enum Status {
    Info(String),
    Error(String),
}

pub struct App {
    settings: crate::settings::Settings,
    version: String,
    /// "What would make this better?" (src/feedback.rs).
    feedback: crate::feedback::Feedback,
    tab: Tab,
    /// Folder text box contents (committed to settings on change).
    folder_text: String,
    plan: Option<Result<Plan, Problem>>,
    status: Option<Status>,
    log: Option<RunLog>,
    next_auto: Option<Instant>,
    tray: Option<Tray>,
    lang: Lang,
    t: &'static Strings,
}

impl App {
    fn new(ctx: &egui::Context) -> Self {
        let mut settings = crate::settings::load();
        let lang = settings.language.unwrap_or_else(Lang::system);
        crate::theme::install_fonts(ctx, &[lang, Lang::system()]);
        if settings.folder.trim().is_empty() {
            settings.folder = crate::settings::default_folder();
        }
        let mut app = Self {
            folder_text: settings.folder.clone(),
            settings,
            version: crate::update::current_version(),
            feedback: {
                let mut f = crate::feedback::Feedback::default();
                f.set_texts(lang.feedback_texts());
                f
            },
            tab: Tab::Preview,
            plan: None,
            status: None,
            log: tidy::load_log(),
            next_auto: None,
            tray: build_tray(ctx, lang.strings()),
            lang,
            t: lang.strings(),
        };
        app.refresh();
        app
    }

    fn folder(&self) -> PathBuf {
        PathBuf::from(self.folder_text.trim())
    }

    fn set_language(&mut self, lang: Lang, ctx: &egui::Context) {
        self.feedback.set_texts(lang.feedback_texts());
        self.lang = lang;
        self.t = lang.strings();
        if let Some(tray) = &self.tray {
            tray.show_item.set_text(self.t.tray_open);
            tray.quit_item.set_text(self.t.tray_quit);
        }
        self.status = None;
        crate::theme::install_fonts(ctx, &[lang, Lang::system()]);
        self.settings.language = Some(lang);
        self.save();
    }

    fn save(&self) {
        crate::settings::save(&self.settings);
    }

    fn compute_plan(&self) -> Result<Plan, Problem> {
        let folder = self.folder();
        if self.folder_text.trim().is_empty() {
            return Err(Problem::ChooseFolder);
        }
        let files = tidy::scan(&folder)?;
        Ok(rules::plan(
            &folder,
            &files,
            &self.settings.rules,
            SystemTime::now(),
            self.settings.quiet_minutes,
            &|p| p.exists(),
        ))
    }

    fn refresh(&mut self) {
        self.plan = Some(self.compute_plan());
    }

    /// Carry out the previewed plan and record it in the undo log.
    fn tidy_now(&mut self, scheduled: bool) {
        let t = self.t;
        let plan = match self.compute_plan() {
            Ok(p) => p,
            Err(e) => {
                self.status = Some(Status::Error(e.text(t)));
                return;
            }
        };
        if plan.moves.is_empty() {
            if !scheduled {
                self.status = Some(Status::Info(t.nothing_to_do.into()));
            }
            self.refresh();
            return;
        }
        let outcome = tidy::execute(&plan.moves);
        let done = outcome.entries.len();
        if done > 0 {
            let log = RunLog {
                time: tidy::now_secs(),
                entries: outcome.entries,
            };
            tidy::save_log(&log);
            self.log = Some(log);
        }
        let n = done.to_string();
        self.status = Some(match outcome.errors.first() {
            None => Status::Info(fill(if scheduled { t.tidied_sched } else { t.tidied }, &[("n", &n)])),
            Some((name, problem)) => Status::Error(fill(
                if scheduled { t.tidied_failed_sched } else { t.tidied_failed },
                &[
                    ("n", &n),
                    ("f", &outcome.errors.len().to_string()),
                    ("err", &format!("{name}: {}", problem.text(t))),
                ],
            )),
        });
        self.refresh();
    }

    fn undo_all(&mut self) {
        let Some(log) = self.log.as_mut() else { return };
        let (mut ok, mut failed, mut bin) = (0, 0, 0);
        for e in log.entries.iter_mut().filter(|e| !e.restored) {
            if e.moved_to.is_none() {
                bin += 1;
                continue;
            }
            match tidy::restore(e) {
                Ok(_) => {
                    e.restored = true;
                    ok += 1;
                }
                Err(_) => failed += 1,
            }
        }
        tidy::save_log(log);
        let t = self.t;
        let mut msg = fill(t.restored_n, &[("n", &ok.to_string())]);
        if failed > 0 {
            msg.push(' ');
            msg.push_str(&fill(t.restore_failed, &[("n", &failed.to_string())]));
        }
        if bin > 0 {
            msg.push(' ');
            msg.push_str(&fill(t.restore_bin, &[("n", &bin.to_string())]));
        }
        self.status = Some(if failed > 0 { Status::Error(msg) } else { Status::Info(msg) });
        self.refresh();
    }

    fn restore_one(&mut self, index: usize) {
        let t = self.t;
        let Some(log) = self.log.as_mut() else { return };
        match tidy::restore(&log.entries[index]) {
            Ok(path) => {
                log.entries[index].restored = true;
                self.status = Some(Status::Info(fill(t.restored_to, &[("path", &path.display().to_string())])));
            }
            Err(e) => self.status = Some(Status::Error(e.text(t))),
        }
        tidy::save_log(log);
        self.refresh();
    }

    fn tick_schedule(&mut self, ctx: &egui::Context) {
        if !self.settings.schedule_enabled {
            self.next_auto = None;
            return;
        }
        let interval = Duration::from_secs(u64::from(self.settings.schedule_minutes.max(1)) * 60);
        let now = Instant::now();
        let due = *self.next_auto.get_or_insert(now + interval);
        if now >= due {
            self.next_auto = Some(now + interval);
            self.tidy_now(true);
        }
        ctx.request_repaint_after(Duration::from_secs(15));
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        let (f5, run, undo) = ctx.input(|i| {
            (
                i.key_pressed(egui::Key::F5),
                i.modifiers.command && i.key_pressed(egui::Key::Enter),
                i.modifiers.command && i.key_pressed(egui::Key::Z),
            )
        });
        if f5 {
            self.refresh();
        }
        if run {
            self.tidy_now(false);
        }
        if undo && !ctx.egui_wants_keyboard_input() {
            self.undo_all();
        }
    }

    fn main_ui(&mut self, ui: &mut egui::Ui) {
        let t = self.t;
        ui.horizontal(|ui| {
            ui.label(t.folder);
            let resp = ui.add(
                egui::TextEdit::singleline(&mut self.folder_text)
                    .desired_width(ui.available_width() - 190.0)
                    .hint_text(t.folder_hint),
            );
            if resp.changed() {
                self.settings.folder = self.folder_text.trim().to_string();
                self.save();
                self.refresh();
            }
            if ui
                .button(t.use_downloads)
                .on_hover_text(t.use_downloads_hint)
                .clicked()
            {
                self.folder_text = crate::settings::default_folder();
                self.settings.folder = self.folder_text.clone();
                self.save();
                self.refresh();
            }
        });
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.tab, Tab::Preview, t.tab_preview);
            ui.selectable_value(&mut self.tab, Tab::Rules, t.tab_rules);
            ui.selectable_value(&mut self.tab, Tab::Undo, t.tab_undo);
            ui.selectable_value(&mut self.tab, Tab::Schedule, t.tab_schedule);
        });
        ui.separator();

        if let Some(status) = &self.status {
            let (text, color) = match status {
                Status::Info(t) => (t, ui.visuals().text_color()),
                Status::Error(t) => (t, ui.visuals().error_fg_color),
            };
            ui.colored_label(color, text);
            ui.add_space(4.0);
        }

        match self.tab {
            Tab::Preview => self.preview_tab(ui),
            Tab::Rules => self.rules_tab(ui),
            Tab::Undo => self.undo_tab(ui),
            Tab::Schedule => self.schedule_tab(ui),
        }
    }

    fn preview_tab(&mut self, ui: &mut egui::Ui) {
        let t = self.t;
        let folder = self.folder();
        let mut do_refresh = false;
        let mut do_run = false;

        match &self.plan {
            None => {}
            Some(Err(e)) => {
                ui.colored_label(ui.visuals().error_fg_color, e.text(t));
                do_refresh = ui.button(t.try_again).clicked();
            }
            Some(Ok(plan)) => {
                ui.horizontal(|ui| {
                    let size = tidy::format_size(plan.total_size());
                    let summary = if plan.moves.is_empty() {
                        t.nothing_to_tidy.to_string()
                    } else if plan.recycle_count() > 0 {
                        fill(
                            t.summary_bin,
                            &[
                                ("n", &plan.move_count().to_string()),
                                ("b", &plan.recycle_count().to_string()),
                                ("size", &size),
                            ],
                        )
                    } else {
                        fill(t.summary, &[("n", &plan.move_count().to_string()), ("size", &size)])
                    };
                    ui.strong(summary);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add_enabled(!plan.moves.is_empty(), egui::Button::new(t.tidy_now))
                            .on_hover_text(t.tidy_now_hint)
                            .clicked()
                        {
                            do_run = true;
                        }
                        do_refresh = ui.button(t.refresh).on_hover_text("F5").clicked();
                    });
                });
                if plan.skipped_busy > 0 {
                    ui.weak(fill(
                        t.skipped_busy,
                        &[("n", &plan.skipped_busy.to_string()), ("m", &self.settings.quiet_minutes.to_string())],
                    ));
                }
                if plan.unmatched > 0 {
                    ui.weak(fill(t.unmatched, &[("n", &plan.unmatched.to_string())]));
                }
                ui.add_space(4.0);

                if plan.moves.is_empty() {
                    ui.add_space(24.0);
                    ui.vertical_centered(|ui| {
                        if !self.settings.rules.iter().any(|r| r.enabled) {
                            ui.label(t.no_rules_on);
                        } else if plan.skipped_busy + plan.unmatched == 0 {
                            ui.label(t.already_tidy);
                        } else {
                            ui.label(t.no_match);
                        }
                    });
                } else {
                    egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                        egui::Grid::new("preview").striped(true).num_columns(4).spacing([14.0, 4.0]).show(ui, |ui| {
                            ui.strong(t.col_file);
                            ui.strong(t.col_size);
                            ui.strong(t.col_goes_to);
                            ui.strong(t.col_rule);
                            ui.end_row();
                            for m in &plan.moves {
                                ui.label(&m.name);
                                ui.label(tidy::format_size(m.size));
                                match &m.dest {
                                    Dest::Recycle => ui.colored_label(ui.visuals().warn_fg_color, t.recycle_bin),
                                    Dest::Folder(p) => {
                                        let rel = p.strip_prefix(&folder).unwrap_or(p);
                                        ui.label(rel.display().to_string())
                                    }
                                };
                                ui.weak(&m.rule);
                                ui.end_row();
                            }
                        });
                    });
                }
            }
        }

        if do_run {
            self.tidy_now(false);
        } else if do_refresh {
            self.status = None;
            self.refresh();
        }
    }

    fn rules_tab(&mut self, ui: &mut egui::Ui) {
        let t = self.t;
        let mut dirty = false;
        let mut remove = None;
        let mut swap: Option<(usize, usize)> = None;
        let count = self.settings.rules.len();

        ui.horizontal(|ui| {
            ui.weak(t.rules_order_hint);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button(t.reset_defaults).clicked() {
                    self.settings.rules = rules::default_rules();
                    dirty = true;
                }
                if ui.button(t.add_rule).clicked() {
                    self.settings.rules.push(Rule::new_move(t.new_rule, "", "Sorted"));
                    dirty = true;
                }
            });
        });
        ui.add_space(4.0);

        if count == 0 {
            ui.add_space(24.0);
            ui.vertical_centered(|ui| ui.label(t.no_rules_yet));
        }

        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            for (i, rule) in self.settings.rules.iter_mut().enumerate() {
                ui.group(|ui| {
                    // The group frame adds its own margin and stroke (and the scroll bar
                    // needs room), so leave space or the right-hand buttons are cut off.
                    ui.set_width((ui.available_width() - 22.0).max(200.0));
                    ui.horizontal(|ui| {
                        dirty |= ui.checkbox(&mut rule.enabled, "").on_hover_text(t.rule_on_off).changed();
                        dirty |= ui
                            .add(egui::TextEdit::singleline(&mut rule.name).desired_width(200.0).hint_text(t.rule_name_hint))
                            .changed();
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.small_button(t.remove).clicked() {
                                remove = Some(i);
                            }
                            if ui.add_enabled(i + 1 < count, egui::Button::new(t.down).small()).clicked() {
                                swap = Some((i, i + 1));
                            }
                            if ui.add_enabled(i > 0, egui::Button::new(t.up).small()).clicked() {
                                swap = Some((i, i - 1));
                            }
                        });
                    });
                    ui.horizontal(|ui| {
                        ui.label(t.file_types);
                        dirty |= ui
                            .add(
                                egui::TextEdit::singleline(&mut rule.extensions)
                                    .desired_width(ui.available_width() - 130.0)
                                    .hint_text(t.ext_hint),
                            )
                            .changed();
                        egui::ComboBox::from_id_salt(("group", i)).selected_text(t.add_group).show_ui(ui, |ui| {
                            let names = [
                                t.group_images,
                                t.group_documents,
                                t.group_archives,
                                t.group_installers,
                                t.group_video,
                                t.group_audio,
                            ];
                            for ((_, exts), name) in rules::GROUPS.iter().zip(names) {
                                if ui.selectable_label(false, name).clicked() {
                                    rule.extensions = rules::add_group(&rule.extensions, exts);
                                    dirty = true;
                                }
                            }
                        });
                    });
                    ui.horizontal(|ui| {
                        ui.label(t.older_than);
                        dirty |= ui
                            .add(egui::DragValue::new(&mut rule.min_age_days).range(0..=3650).suffix(t.days_suffix))
                            .changed();
                        ui.label(format!("   {}", t.larger_than));
                        dirty |= ui
                            .add(egui::DragValue::new(&mut rule.min_size_mb).range(0..=1_000_000).suffix(" MB"))
                            .changed();
                        ui.weak(t.any_hint);
                    });
                    ui.horizontal(|ui| {
                        ui.label(t.then);
                        let mut recycle = rule.action == Action::Recycle;
                        egui::ComboBox::from_id_salt(("action", i))
                            .selected_text(if recycle { t.send_to_bin } else { t.move_to_folder })
                            .show_ui(ui, |ui| {
                                dirty |= ui.selectable_value(&mut recycle, false, t.move_to_folder).changed();
                                dirty |= ui.selectable_value(&mut recycle, true, t.send_to_bin).changed();
                            });
                        match (&rule.action, recycle) {
                            (Action::MoveTo(_), true) => rule.action = Action::Recycle,
                            (Action::Recycle, false) => rule.action = Action::MoveTo(String::new()),
                            _ => {}
                        }
                        if let Action::MoveTo(folder) = &mut rule.action {
                            dirty |= ui
                                .add(egui::TextEdit::singleline(folder).desired_width(180.0).hint_text(t.subfolder_hint))
                                .changed();
                            if rules::sanitize_subfolder(folder).is_none() {
                                ui.colored_label(ui.visuals().error_fg_color, t.needs_plain);
                            }
                        }
                    });
                });
            }
        });

        if let Some(i) = remove {
            self.settings.rules.remove(i);
            dirty = true;
        }
        if let Some((a, b)) = swap {
            self.settings.rules.swap(a, b);
            dirty = true;
        }
        if dirty {
            self.save();
            self.refresh();
        }
    }

    fn undo_tab(&mut self, ui: &mut egui::Ui) {
        let t = self.t;
        let Some(log) = &self.log else {
            ui.add_space(24.0);
            ui.vertical_centered(|ui| ui.label(t.no_run_yet));
            return;
        };
        let pending = log.entries.iter().filter(|e| !e.restored && e.moved_to.is_some()).count();
        let in_bin = log.entries.iter().filter(|e| !e.restored && e.moved_to.is_none()).count();
        let ago = tidy::now_secs().saturating_sub(log.time);
        let mut undo_all = false;
        let mut restore = None;
        let mut open_bin = false;

        ui.horizontal(|ui| {
            ui.strong(fill(
                t.last_run,
                &[("ago", &tidy::format_ago(ago, t)), ("n", &log.entries.len().to_string())],
            ));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add_enabled(pending > 0, egui::Button::new(t.undo_whole))
                    .on_hover_text("Ctrl+Z")
                    .clicked()
                {
                    undo_all = true;
                }
                if in_bin > 0 && ui.button(t.open_bin).clicked() {
                    open_bin = true;
                }
            });
        });
        if pending == 0 && in_bin == 0 {
            ui.weak(t.all_put_back);
        }
        ui.add_space(4.0);
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            egui::Grid::new("undo").striped(true).num_columns(3).spacing([14.0, 4.0]).show(ui, |ui| {
                for (i, e) in log.entries.iter().enumerate() {
                    let name = e.original.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    ui.label(name);
                    match (&e.moved_to, e.restored) {
                        (_, true) => {
                            ui.weak(t.restored);
                        }
                        (None, false) => {
                            ui.colored_label(ui.visuals().warn_fg_color, t.in_bin_row);
                        }
                        (Some(p), false) => {
                            let dir = p.parent().and_then(|d| d.file_name()).map(|n| n.to_string_lossy().into_owned());
                            ui.weak(fill(t.now_in, &[("dir", &dir.unwrap_or_default())]));
                        }
                    }
                    if !e.restored && e.moved_to.is_some() && ui.small_button(t.restore).clicked() {
                        restore = Some(i);
                    }
                    ui.end_row();
                }
            });
        });

        if open_bin {
            let _ = std::process::Command::new("explorer.exe").arg("shell:RecycleBinFolder").spawn();
        }
        if undo_all {
            self.undo_all();
        } else if let Some(i) = restore {
            self.restore_one(i);
        }
    }

    fn schedule_tab(&mut self, ui: &mut egui::Ui) {
        let t = self.t;
        let mut dirty = false;
        ui.add_space(4.0);
        if ui
            .checkbox(&mut self.settings.schedule_enabled, t.sched_auto)
            .changed()
        {
            self.next_auto = None;
            dirty = true;
        }
        ui.add_enabled_ui(self.settings.schedule_enabled, |ui| {
            ui.horizontal(|ui| {
                ui.label(t.run_every);
                if ui
                    .add(egui::DragValue::new(&mut self.settings.schedule_minutes).range(5..=10_080).suffix(t.minutes_suffix))
                    .changed()
                {
                    self.next_auto = None;
                    dirty = true;
                }
            });
        });
        ui.horizontal(|ui| {
            ui.label(t.leave_alone);
            dirty |= ui
                .add(egui::DragValue::new(&mut self.settings.quiet_minutes).range(0..=1440).suffix(t.minutes_suffix))
                .changed();
        });
        ui.add_space(8.0);
        ui.weak(t.sched_note1);
        ui.weak(t.sched_note2);
        ui.weak(t.sched_note3);
        if dirty {
            self.save();
            self.refresh();
        }
    }

    fn footer(&mut self, ui: &mut egui::Ui) {
        let t = self.t;
        ui.horizontal(|ui| {
            let mut auto_update = self.settings.auto_update;
            if ui
                .checkbox(&mut auto_update, t.auto_update)
                .on_hover_text(t.auto_update_hint)
                .changed()
            {
                self.settings.auto_update = auto_update;
                crate::settings::save(&self.settings);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.weak(format!("v{}", self.version));
                ui.add_space(8.0);
                self.feedback.link(ui);
                ui.add_space(8.0);
                let mut chosen = self.lang;
                egui::ComboBox::from_id_salt("language")
                    .selected_text(self.lang.name())
                    .show_ui(ui, |ui| {
                        for lang in Lang::ALL {
                            ui.selectable_value(&mut chosen, lang, lang.name());
                        }
                    })
                    .response
                    .on_hover_text(t.language);
                if chosen != self.lang {
                    self.set_language(chosen, ui.ctx());
                }
            });
        });
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui_root: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui_root.ctx().clone();
        // Closing the window keeps the scheduled run going in the tray.
        if self.tray.is_some() && self.settings.schedule_enabled && ctx.input(|i| i.viewport().close_requested()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }
        self.handle_shortcuts(&ctx);
        self.tick_schedule(&ctx);
        egui::Panel::bottom("footer").show(ui_root, |ui| self.footer(ui));
        egui::CentralPanel::default().show(ui_root, |ui| self.main_ui(ui));
            let feedback_ctx = ui_root.ctx().clone();
        self.feedback.show(&feedback_ctx, &self.version, false);
    }
}

fn build_tray(ctx: &egui::Context, t: &Strings) -> Option<Tray> {
    let menu = Menu::new();
    let show = MenuItem::with_id(ID_SHOW, t.tray_open, true, None);
    let quit = MenuItem::with_id(ID_QUIT, t.tray_quit, true, None);
    menu.append_items(&[&show, &quit]).ok()?;
    // The same drawn mark as the exe icon (assets/make-icon.ps1), 64 x 64 RGBA.
    let image = Icon::from_rgba(include_bytes!("../assets/icon-64.rgba").to_vec(), 64, 64).ok()?;
    let icon = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_tooltip("Downloads Tidy")
        .with_icon(image)
        .build()
        .ok()?;
    let show_ctx = ctx.clone();
    TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
        if let TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        } = e
        {
            show_window(&show_ctx);
        }
    }));
    let menu_ctx = ctx.clone();
    MenuEvent::set_event_handler(Some(move |e: MenuEvent| match e.id.as_ref() {
        ID_SHOW => show_window(&menu_ctx),
        ID_QUIT => std::process::exit(0),
        _ => {}
    }));
    Some(Tray { _icon: icon, show_item: show, quit_item: quit })
}

fn show_window(ctx: &egui::Context) {
    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
    ctx.request_repaint();
}
