use std::collections::HashSet;
use std::fmt::Write;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use hestia_core::appearance::{Appearance, LaunchStyle, PaletteRole, ThemePack, read_theme_pack};
use hestia_core::store::{AppearanceTheme, Store};
use slint::{Color, ComponentHandle, Model, ModelRc, SharedString, StyledText, VecModel};

use crate::{AppWindow, InstalledThemePack, PaletteOverride, Theme, ThemeStyle, VoltageBurst, theme_file};

const APPEARANCE_ERROR: i32 = -2;

#[derive(Default)]
struct Catalogue {
    saved: Appearance,
    preview: Option<ThemePack>,
    reading_file: bool,
}

#[derive(Clone, Copy)]
enum Selection<'a> {
    BuiltIn(AppearanceTheme),
    Imported(&'a ThemePack),
    Preview(&'a ThemePack),
}

impl Selection<'_> {
    fn base(self) -> AppearanceTheme {
        match self {
            Self::BuiltIn(base) => base,
            Self::Imported(pack) | Self::Preview(pack) => pack.base,
        }
    }
}

impl Catalogue {
    fn choices(&self) -> impl Iterator<Item = Selection<'_>> {
        AppearanceTheme::ALL
            .into_iter()
            .filter(|theme| !self.saved.hidden_themes.contains(theme))
            .map(Selection::BuiltIn)
            .chain(self.saved.packs.iter().map(Selection::Imported))
            .chain(self.preview.iter().map(Selection::Preview))
    }

    fn index(&self, selection: Selection<'_>) -> Option<i32> {
        self.choices()
            .position(|entry| match (selection, entry) {
                (Selection::BuiltIn(a), Selection::BuiltIn(b)) => a == b,
                (Selection::Imported(a), Selection::Imported(b)) | (Selection::Preview(a), Selection::Preview(b)) => {
                    a.id == b.id
                }
                _ => false,
            })
            .map(|i| i as i32)
    }

    fn active_index(&self) -> i32 {
        self.saved
            .active_pack
            .as_ref()
            .and_then(|id| self.saved.packs.iter().find(|pack| &pack.id == id))
            .and_then(|pack| self.index(Selection::Imported(pack)))
            .or_else(|| self.index(Selection::BuiltIn(self.saved.theme)))
            .unwrap_or(-1)
    }

    fn ensure_active(&mut self) {
        if self
            .saved
            .active_pack
            .as_ref()
            .is_some_and(|id| self.saved.packs.iter().any(|pack| &pack.id == id))
        {
            return;
        }
        self.saved.active_pack = None;
        if !self.saved.hidden_themes.contains(&self.saved.theme) {
            return;
        }
        if let Some(theme) = AppearanceTheme::ALL
            .into_iter()
            .find(|theme| !self.saved.hidden_themes.contains(theme))
        {
            self.saved.theme = theme;
        } else if let Some(pack) = self.saved.packs.first() {
            self.saved.theme = pack.base;
            self.saved.active_pack = Some(pack.id.clone());
        } else {
            self.saved.theme = AppearanceTheme::Hearth;
        }
    }

    fn update_options(&self, ui: &AppWindow) {
        let builtin_names = ui.get_builtin_theme_names();
        let mut names: Vec<SharedString> = Vec::new();
        let mut styles = Vec::new();
        for choice in self.choices() {
            let mut style = ThemeStyle {
                base: choice.base().index() as i32,
                ..Default::default()
            };
            match choice {
                Selection::BuiltIn(base) => names.push(builtin_names.row_data(base.index()).unwrap_or_default()),
                Selection::Imported(pack) | Selection::Preview(pack) => {
                    let update = matches!(choice, Selection::Preview(_))
                        && self.saved.packs.iter().any(|saved| saved.id == pack.id);
                    names.push(if update {
                        format!("{} (preview)", pack.name).into()
                    } else {
                        pack.name.as_str().into()
                    });
                    style.colors = model(
                        PaletteRole::ALL
                            .into_iter()
                            .map(|role| {
                                pack.color(role)
                                    .map_or_else(PaletteOverride::default, |[red, green, blue, alpha]| {
                                        PaletteOverride {
                                            supplied: true,
                                            color: Color::from_argb_u8(alpha, red, green, blue),
                                        }
                                    })
                            })
                            .collect(),
                    );
                }
            }
            styles.push(style);
        }
        let mut menu = names.clone();
        menu.push("Manage themes".into());
        menu.push("Load Theme Pack from File".into());
        ui.set_theme_names(model(names));
        ui.set_theme_menu(model(menu));
        ui.set_theme_styles(model(styles));
        ui.set_can_restore_themes(!self.saved.hidden_themes.is_empty());
    }

    fn open_manager(&self, ui: &AppWindow) {
        let active = self.active_index();
        let builtin_names = ui.get_builtin_theme_names();
        let rows = self
            .choices()
            .enumerate()
            .filter_map(|(i, choice)| {
                let active = i as i32 == active;
                match choice {
                    Selection::BuiltIn(theme) => Some(InstalledThemePack {
                        name: builtin_names.row_data(theme.index()).unwrap_or_default(),
                        builtin_index: theme.index() as i32,
                        active,
                        ..Default::default()
                    }),
                    Selection::Imported(pack) => Some(InstalledThemePack {
                        id: pack.id.as_str().into(),
                        name: pack.name.as_str().into(),
                        builtin_index: -1,
                        active,
                        ..Default::default()
                    }),
                    Selection::Preview(_) => None,
                }
            })
            .collect();
        ui.set_installed_theme_packs(model(rows));
    }

    fn remove(
        &mut self,
        builtins: &[AppearanceTheme],
        ids: &HashSet<&str>,
        draft: i32,
        store: &Store,
    ) -> std::io::Result<i32> {
        let mut next = self.snapshot();
        next.saved.hidden_themes.extend_from_slice(builtins);
        next.saved.packs.retain(|pack| !ids.contains(pack.id.as_str()));
        if next.preview.as_ref().is_some_and(|pack| ids.contains(pack.id.as_str())) {
            next.preview = None;
        }
        self.apply_catalogue(next, draft, store)
    }

    fn restore(&mut self, draft: i32, store: &Store) -> std::io::Result<i32> {
        let mut next = self.snapshot();
        next.saved.hidden_themes.clear();
        self.apply_catalogue(next, draft, store)
    }

    fn snapshot(&self) -> Self {
        Self {
            saved: self.saved.clone(),
            preview: self.preview.clone(),
            reading_file: self.reading_file,
        }
    }

    fn apply_catalogue(&mut self, mut next: Self, draft: i32, store: &Store) -> std::io::Result<i32> {
        next.ensure_active();
        let index = usize::try_from(draft)
            .ok()
            .and_then(|i| self.choices().nth(i))
            .and_then(|selection| match selection {
                Selection::BuiltIn(_) => next.index(selection),
                Selection::Imported(_) | Selection::Preview(_) => next
                    .index(selection)
                    .or_else(|| next.index(Selection::BuiltIn(selection.base()))),
            })
            .unwrap_or_else(|| next.active_index());
        store.save_appearance(&next.saved)?;
        *self = next;
        Ok(index)
    }

    fn save(&mut self, index: i32, style: LaunchStyle, store: &Store) -> std::io::Result<i32> {
        let mut saved = self.saved.clone();
        saved.launch_style = style;
        match usize::try_from(index).ok().and_then(|i| self.choices().nth(i)) {
            Some(Selection::BuiltIn(base)) => {
                saved.theme = base;
                saved.active_pack = None;
            }
            Some(Selection::Imported(pack) | Selection::Preview(pack)) => {
                saved.theme = pack.base;
                saved.active_pack = Some(pack.id.clone());
                if let Some(existing) = saved.packs.iter_mut().find(|existing| existing.id == pack.id) {
                    *existing = pack.clone();
                } else {
                    saved.packs.push(pack.clone());
                }
            }
            None if index == -1 && self.active_index() == -1 => {}
            None => return Err(std::io::Error::other("theme selection no longer exists")),
        }
        store.save_appearance(&saved)?;
        self.saved = saved;
        self.preview = None;
        Ok(self.active_index())
    }
}

fn model<T: Clone + 'static>(items: Vec<T>) -> ModelRc<T> {
    ModelRc::from(Rc::new(VecModel::from(items)))
}

pub(crate) fn install(ui: &AppWindow, data_dir: PathBuf, picker: theme_file::Picker) {
    ui.global::<Theme>().on_spectrum_heading(spectrum_heading);
    ui.global::<Theme>().on_spectrum_color(|phase| {
        let [r, g, b] = spectrum_rgb(phase, 0);
        Color::from_rgb_u8(r, g, b)
    });
    ui.global::<Theme>().on_voltage_bursts(voltage_bursts);
    let saved = Store::open(&data_dir)
        .and_then(|store| store.load_appearance())
        .unwrap_or_else(|error| {
            log::warn!("could not load appearance: {error}");
            Appearance::default()
        });
    let mut state = Catalogue {
        saved,
        ..Default::default()
    };
    state.saved.packs.retain(|pack| pack.validate().is_ok());
    state.ensure_active();
    state.update_options(ui);
    ui.set_saved_theme(state.active_index());
    ui.set_saved_launch_style(state.saved.launch_style.index() as i32);
    let state = Arc::new(Mutex::new(state));

    let window = ui.as_weak();
    let catalogue = state.clone();
    let save_dir = data_dir.clone();
    ui.on_save_theme(move |index, launch| {
        let Some(&style) = LaunchStyle::ALL.get(launch as usize) else {
            return APPEARANCE_ERROR;
        };
        let Some(window) = window.upgrade() else {
            return APPEARANCE_ERROR;
        };
        let mut catalogue = catalogue.lock().unwrap();
        match Store::open(&save_dir).and_then(|store| catalogue.save(index, style, &store)) {
            Ok(index) => {
                catalogue.update_options(&window);
                index
            }
            Err(error) => {
                log::warn!("could not save appearance: {error}");
                APPEARANCE_ERROR
            }
        }
    });

    let window = ui.as_weak();
    let catalogue = state.clone();
    ui.on_open_theme_manager(move || {
        if let Some(window) = window.upgrade() {
            catalogue.lock().unwrap().open_manager(&window);
        }
    });

    let window = ui.as_weak();
    let catalogue = state.clone();
    let remove_dir = data_dir.clone();
    ui.on_remove_theme_packs(move |draft| {
        let Some(window) = window.upgrade() else {
            return APPEARANCE_ERROR;
        };
        let selected: Vec<_> = window
            .get_installed_theme_packs()
            .iter()
            .filter(|pack| pack.checked)
            .collect();
        let builtins = selected
            .iter()
            .filter_map(|row| AppearanceTheme::ALL.get(row.builtin_index as usize).copied())
            .collect::<Vec<_>>();
        let ids = selected
            .iter()
            .filter(|row| row.builtin_index < 0)
            .map(|row| row.id.as_str())
            .collect();
        let mut catalogue = catalogue.lock().unwrap();
        let had_preview = catalogue.preview.is_some();
        match Store::open(&remove_dir).and_then(|store| catalogue.remove(&builtins, &ids, draft, &store)) {
            Ok(index) => {
                catalogue.update_options(&window);
                window.set_saved_theme(catalogue.active_index());
                if had_preview && catalogue.preview.is_none() {
                    window.set_theme_import_message("".into());
                }
                index
            }
            Err(error) => {
                log::warn!("could not remove themes: {error}");
                APPEARANCE_ERROR
            }
        }
    });

    let window = ui.as_weak();
    let catalogue = state.clone();
    ui.on_restore_builtin_themes(move |draft| {
        let Some(window) = window.upgrade() else {
            return APPEARANCE_ERROR;
        };
        let mut catalogue = catalogue.lock().unwrap();
        match Store::open(&data_dir).and_then(|store| catalogue.restore(draft, &store)) {
            Ok(index) => {
                catalogue.update_options(&window);
                window.set_saved_theme(catalogue.active_index());
                index
            }
            Err(error) => {
                log::warn!("could not restore built-in themes: {error}");
                APPEARANCE_ERROR
            }
        }
    });

    let window = ui.as_weak();
    let catalogue = state.clone();
    ui.on_discard_theme_preview(move || {
        let mut catalogue = catalogue.lock().unwrap();
        if catalogue.preview.take().is_some()
            && let Some(window) = window.upgrade()
        {
            catalogue.update_options(&window);
        }
    });

    let window = ui.as_weak();
    ui.on_import_theme(move |session| {
        {
            let mut catalogue = state.lock().unwrap();
            if catalogue.reading_file {
                return;
            }
            catalogue.reading_file = true;
        }
        let state = state.clone();
        let window = window.clone();
        picker.open(Box::new(move |result| {
            let result = result.and_then(|file| file.map(|bytes| read_theme_pack(&bytes)).transpose());
            let _ = window.upgrade_in_event_loop(move |ui| {
                let mut catalogue = state.lock().unwrap();
                catalogue.reading_file = false;
                if ui.get_screen() != 3 || ui.get_appearance_session() != session {
                    return;
                }
                match result {
                    Ok(Some(pack)) => {
                        catalogue.preview = Some(pack);
                        catalogue.update_options(&ui);
                        if let Some(index) = catalogue
                            .preview
                            .as_ref()
                            .and_then(|pack| catalogue.index(Selection::Preview(pack)))
                        {
                            ui.invoke_preview_theme(index);
                        }
                        ui.set_theme_import_message("Theme pack preview. Save to keep it.".into());
                    }
                    Ok(None) => {}
                    Err(error) => ui.set_theme_import_message(error.into()),
                }
            });
        }));
    });
}

pub(crate) fn voltage_bursts(width: f32, height: f32, radius: f32, tick: i32) -> ModelRc<VoltageBurst> {
    if width <= 0.0 || height <= 0.0 {
        return ModelRc::default();
    }
    let radius = radius.clamp(0.0, width.min(height) / 4.0);
    let perimeter = 2.0 * (width + height - 4.0 * radius) + std::f32::consts::TAU * radius;
    let scale = (width.min(height) / 38.0).clamp(0.45, 1.0);
    let panel = width.to_bits().rotate_left(13) ^ height.to_bits();
    let mut bursts = Vec::new();
    for (lane, period) in [41, 59, 83].into_iter().enumerate() {
        let slot = tick.div_euclid(period) as u32;
        let seed = slot.wrapping_mul(0x9e37_79b9) ^ (lane as u32 * 0x3cd9_1a5f) ^ panel;
        let random = |n: u32| arc_unit(seed.wrapping_add(n * 0x0001_359b));
        let start = if slot == 0 && lane == 0 {
            0
        } else {
            (random(1) * (period - 14) as f32) as i32
        };
        let age = tick.rem_euclid(period) - start;
        let life = 7 + (random(2) * 7.0) as i32;
        if !(0..life).contains(&age) {
            continue;
        }
        // Each strike keeps its origin. Its tip snaps outward over the first
        // few frames, then the whole channel cools and disappears.
        let anchor = random(3) * perimeter;
        let direction = if random(4) < 0.5 { -1.0 } else { 1.0 };
        let reach = (12.0 + 12.0 * random(5)) * scale * if random(6) < 0.42 { -1.0 } else { 1.0 };
        let span = (perimeter * 0.15).min(52.0) * (0.54 + 0.46 * random(7));
        let grow = (0.62 + age as f32 * 0.19).min(1.0);
        let origin = edge_point(width, height, radius, anchor, -1.0);
        let tip = edge_point(
            width,
            height,
            radius,
            (anchor + direction * span * grow).rem_euclid(perimeter),
            reach * grow,
        );
        let dx = tip.0 - origin.0;
        let dy = tip.1 - origin.1;
        let distance = dx.hypot(dy).max(1.0);
        let normal = (-dy / distance, dx / distance);
        let points: [(f32, f32); 10] = std::array::from_fn(|step| {
            let portion = step as f32 / 9.0;
            let kink = (random(10 + step as u32) - 0.5) * 15.0 * scale * (std::f32::consts::PI * portion).sin();
            (
                origin.0 + dx * portion + normal.0 * kink,
                origin.1 + dy * portion + normal.1 * kink,
            )
        });
        let trace = |points: &[(f32, f32)]| {
            let (x, y) = points[0];
            let mut path = String::new();
            let _ = write!(path, "M{x:.1} {y:.1} ");
            for (x, y) in &points[1..] {
                let _ = write!(path, "L{x:.1} {y:.1} ");
            }
            path.into()
        };
        let mut branches = String::new();
        for step in [3, 6] {
            let (x, y) = points[step];
            let wavering = random(23 + step as u32);
            let fork = (if wavering < 0.5 { -1.0 } else { 1.0 }) * (6.0 + 10.0 * wavering) * scale;
            let x2 = x + dx * 0.14 + normal.0 * fork * 0.48;
            let y2 = y + dy * 0.14 + normal.1 * fork * 0.48;
            let x3 = x + dx * 0.22 + normal.0 * fork;
            let y3 = y + dy * 0.22 + normal.1 * fork;
            let _ = write!(branches, "M{x:.1} {y:.1} L{x2:.1} {y2:.1} L{x3:.1} {y3:.1} ");
        }
        let fade = 1.0 - age as f32 / life as f32;
        bursts.push(VoltageBurst {
            root_trace: trace(&points[..3]),
            arc: trace(&points[2..]),
            branches: branches.into(),
            strength: fade * (0.72 + 0.28 * random(31 + (age / 2) as u32)),
        });
    }
    model(bursts)
}

fn arc_unit(mut seed: u32) -> f32 {
    seed = (seed ^ (seed >> 16)).wrapping_mul(0x7feb_352d);
    seed = (seed ^ (seed >> 15)).wrapping_mul(0x846c_a68b);
    ((seed ^ (seed >> 16)) & 0xffff) as f32 / 65_536.0
}

fn edge_point(width: f32, height: f32, radius: f32, mut distance: f32, offset: f32) -> (f32, f32) {
    let turn = std::f32::consts::FRAC_PI_2 * radius;
    let corners = [
        (width - radius, radius, 1.0, 0.0, width - 2.0 * radius),
        (width - radius, height - radius, 0.0, 1.0, height - 2.0 * radius),
        (radius, height - radius, -1.0, 0.0, width - 2.0 * radius),
        (radius, radius, 0.0, -1.0, height - 2.0 * radius),
    ];
    for (x, y, dx, dy, straight) in corners {
        if distance < straight {
            let along = distance - straight;
            return (
                x + dx * along + dy * (radius + offset),
                y + dy * along - dx * (radius + offset),
            );
        }
        distance -= straight;
        if distance < turn {
            let (sin, cos) = (distance / radius).sin_cos();
            let reach = radius + offset;
            return (x + (dy * cos + dx * sin) * reach, y + (dy * sin - dx * cos) * reach);
        }
        distance -= turn;
    }
    (radius, -offset)
}

const SPECTRUM_COLORS: [[usize; 3]; 7] = [
    [255, 116, 157],
    [255, 209, 113],
    [122, 251, 184],
    [114, 230, 255],
    [191, 156, 255],
    [255, 133, 239],
    [255, 116, 157],
];
const SPECTRUM_CYCLE: usize = 96;

fn spectrum_rgb(phase: i32, offset: usize) -> [u8; 3] {
    let phase = phase.rem_euclid(SPECTRUM_CYCLE as i32) as usize;
    let breath = 0.90 + 0.10 * (phase as f32 * 2.0 * std::f32::consts::TAU / SPECTRUM_CYCLE as f32).cos();
    let position = (offset + SPECTRUM_CYCLE - phase) % SPECTRUM_CYCLE * (SPECTRUM_COLORS.len() - 1);
    let stop = position / SPECTRUM_CYCLE;
    let mix = position % SPECTRUM_CYCLE;
    [0, 1, 2].map(|k| {
        let value = (SPECTRUM_COLORS[stop][k] * (SPECTRUM_CYCLE - mix) + SPECTRUM_COLORS[stop + 1][k] * mix) as f32
            / SPECTRUM_CYCLE as f32;
        (value * breath).round() as u8
    })
}

pub(crate) fn spectrum_heading(title: SharedString, phase: i32) -> StyledText {
    let steps = title.chars().count().saturating_sub(1).max(1);
    let mut markup = String::from("**");
    for (i, letter) in title.chars().enumerate() {
        let offset = i * 5 * SPECTRUM_CYCLE / (steps * (SPECTRUM_COLORS.len() - 1));
        let [r, g, b] = spectrum_rgb(phase, offset);
        // Numeric entities keep title characters separate from the markup.
        let _ = write!(
            markup,
            "<font color='#{r:02x}{g:02x}{b:02x}'>&#{};</font>",
            u32::from(letter)
        );
    }
    markup.push_str("**");
    StyledText::from_markdown(&markup).unwrap_or_else(|_| StyledText::from_plain_text(&title))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn electric_discharges_stay_anchored_and_leave_quiet_intervals() {
        let sample = |tick| voltage_bursts(360.0, 132.0, 7.0, tick);
        let origin = |burst: &VoltageBurst| {
            burst
                .root_trace
                .split_whitespace()
                .take(2)
                .collect::<Vec<_>>()
                .join(" ")
        };
        let first = sample(0).row_data(0).unwrap();
        let extending = sample(1).row_data(0).unwrap();
        assert_eq!(origin(&first), origin(&extending));
        assert_ne!(first.arc, extending.arc);

        let mut origins = HashSet::new();
        let mut was_quiet = false;
        for tick in 0..250 {
            let frame = sample(tick);
            was_quiet |= frame.row_count() == 0;
            origins.extend(frame.iter().map(|burst| origin(&burst)));
        }
        assert!(was_quiet);
        assert!(origins.len() > 5);
    }

    #[test]
    fn removing_a_pack_preserves_surviving_selection_and_changes_state_only_after_save() {
        let dir = std::env::temp_dir().join(format!("hestia-theme-remove-{}", std::process::id()));
        let store = Store::open(&dir).unwrap();
        let harbor = read_theme_pack(include_bytes!("../../../tools/theme-packs/harbor.zip")).unwrap();
        let blue = read_theme_pack(include_bytes!("../../../tools/theme-packs/blue.zip")).unwrap();
        let mut catalogue = Catalogue {
            saved: Appearance {
                theme: blue.base,
                active_pack: Some(blue.id.clone()),
                packs: vec![harbor.clone(), blue.clone()],
                launch_style: LaunchStyle::Orbit,
                ..Default::default()
            },
            preview: Some(harbor.clone()),
            ..Default::default()
        };
        store.save_appearance(&catalogue.saved).unwrap();
        let first_pack = AppearanceTheme::ALL.len() as i32;
        let selected = HashSet::from([harbor.id.as_str()]);
        let obstruction = dir.join(".appearance.json.tmp");
        std::fs::create_dir(&obstruction).unwrap();
        assert!(catalogue.remove(&[], &selected, first_pack + 1, &store).is_err());
        assert_eq!(catalogue.active_index(), first_pack + 1);
        assert!(catalogue.preview.is_some());
        std::fs::remove_dir(obstruction).unwrap();

        assert_eq!(
            catalogue.remove(&[], &selected, first_pack + 1, &store).unwrap(),
            first_pack
        );
        assert_eq!(catalogue.active_index(), first_pack);
        assert!(catalogue.preview.is_none());
        let saved = Store::open(&dir).unwrap().load_appearance().unwrap();
        assert_eq!(saved.active_pack.as_deref(), Some(blue.id.as_str()));
        assert_eq!(saved.packs.len(), 1);
        assert_eq!(saved.launch_style, LaunchStyle::Orbit);

        // The imported pack stays eligible even when its built-in base is hidden.
        assert_eq!(
            catalogue
                .remove(&AppearanceTheme::ALL, &HashSet::new(), first_pack, &store)
                .unwrap(),
            0
        );
        assert_eq!(catalogue.active_index(), 0);
        assert_eq!(catalogue.restore(0, &store).unwrap(), first_pack);
        assert_eq!(catalogue.active_index(), first_pack);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(all(target_os = "linux", debug_assertions))]
    #[test]
    fn manager_removes_all_themes_with_a_remote_and_restores_builtins() {
        use i_slint_backend_testing::ElementHandle;
        use slint::platform::{Key, PointerEventButton, WindowEvent};
        use std::time::Duration;

        i_slint_backend_testing::init_no_event_loop();
        let dir = std::env::temp_dir().join(format!("hestia-theme-manager-{}", std::process::id()));
        let store = Store::open(&dir).unwrap();
        let harbor = read_theme_pack(include_bytes!("../../../tools/theme-packs/harbor.zip")).unwrap();
        let blue = read_theme_pack(include_bytes!("../../../tools/theme-packs/blue.zip")).unwrap();
        store
            .save_appearance(&Appearance {
                theme: blue.base,
                active_pack: Some(blue.id.clone()),
                packs: vec![harbor, blue],
                launch_style: LaunchStyle::Orbit,
                ..Default::default()
            })
            .unwrap();

        let ui = AppWindow::new().unwrap();
        install(&ui, dir.clone(), theme_file::Picker::new());
        ui.set_starting(false);
        ui.set_is_android(true);
        ui.show().unwrap();
        ui.window().set_size(slint::LogicalSize::new(432.0, 880.0));
        let settle = || {
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(400));
            slint::platform::update_timers_and_animations();
        };
        let tap = |label: &str| {
            ElementHandle::find_by_accessible_label(&ui, label)
                .next()
                .unwrap_or_else(|| panic!("missing {label}"))
                .mock_single_click(PointerEventButton::Left);
            settle();
        };
        let key = |key: Key| {
            ui.window().dispatch_event(WindowEvent::KeyPressed { text: key.into() });
            ui.window()
                .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
            settle();
        };

        ui.set_screen(3);
        settle();
        tap("Theme");
        tap("Manage themes");
        assert_eq!(
            ui.get_installed_theme_packs().row_count(),
            AppearanceTheme::ALL.len() + 2
        );
        tap("Harbor");
        tap("Cancel");
        assert_eq!(store.load_appearance().unwrap().packs.len(), 2);

        tap("Theme");
        tap("Manage themes");
        assert!(ui.get_installed_theme_packs().iter().all(|pack| !pack.checked));
        key(Key::DownArrow);
        for i in 0..ui.get_installed_theme_packs().row_count() {
            if i > 0 {
                key(Key::DownArrow);
            }
            key(Key::Return);
        }
        assert!(ui.get_installed_theme_packs().iter().all(|pack| pack.checked));
        key(Key::DownArrow);
        key(Key::RightArrow);
        key(Key::Return);
        let saved = Store::open(&dir).unwrap().load_appearance().unwrap();
        assert!(saved.packs.is_empty());
        assert_eq!(saved.active_pack, None);
        assert_eq!(saved.hidden_themes.len(), AppearanceTheme::ALL.len());
        assert_eq!(saved.theme, AppearanceTheme::Hearth);
        assert_eq!(saved.launch_style, LaunchStyle::Orbit);
        assert_eq!(ui.get_saved_theme(), -1);
        assert_eq!(ui.get_theme_names().row_count(), 0);
        assert_eq!(ui.global::<Theme>().get_selection(), 0);

        tap("Theme");
        tap("Manage themes");
        assert_eq!(ui.get_installed_theme_packs().row_count(), 0);
        tap("Restore built-in themes");
        assert!(store.load_appearance().unwrap().hidden_themes.is_empty());
        assert_eq!(ui.get_theme_names().row_count(), AppearanceTheme::ALL.len());
        assert_eq!(ui.get_saved_theme(), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn saving_a_pack_keeps_it_for_other_selections_and_replaces_the_same_id() {
        let dir = std::env::temp_dir().join(format!("hestia-theme-catalogue-{}", std::process::id()));
        let store = Store::open(&dir).unwrap();
        let starter = read_theme_pack(include_bytes!("../../../tools/theme-packs/harbor.zip")).unwrap();
        let imported = AppearanceTheme::ALL.len() as i32;
        let mut catalogue = Catalogue {
            preview: Some(starter.clone()),
            ..Default::default()
        };
        assert_eq!(catalogue.save(imported, LaunchStyle::Orbit, &store).unwrap(), imported);
        let saved = store.load_appearance().unwrap();
        assert_eq!(saved.packs.len(), 1);
        assert_eq!(saved.active_pack.as_deref(), Some(starter.id.as_str()));
        assert_eq!(saved.launch_style, LaunchStyle::Orbit);
        assert_eq!(catalogue.save(1, LaunchStyle::Still, &store).unwrap(), 1);
        assert_eq!(store.load_appearance().unwrap().packs.len(), 1);

        let mut revision = starter;
        revision.name = "Harbor revision".into();
        catalogue.preview = Some(revision);
        assert_eq!(
            catalogue.save(imported + 1, LaunchStyle::Flame, &store).unwrap(),
            imported
        );
        let saved = Store::open(&dir).unwrap().load_appearance().unwrap();
        assert_eq!(saved.packs.len(), 1);
        assert_eq!(saved.packs[0].name, "Harbor revision");
        assert_eq!(saved.launch_style, LaunchStyle::Flame);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
