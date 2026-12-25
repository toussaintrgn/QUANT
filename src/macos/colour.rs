//! Display colour is not ported to macOS yet. The interface matches
//! `linux/colour.rs`, so the rest of the app does not need to know.
#![allow(dead_code)]
use super::{MUTED, tr};
use eframe::egui::Ui;
use serde::{Deserialize, Serialize};

#[derive(Clone, Default, Debug, PartialEq)]
pub struct Output {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {}

pub fn outputs() -> Vec<Output> {
    Vec::new()
}

#[derive(Default)]
pub struct Panel {}
impl Panel {
    pub fn restore(&mut self, _s: &Settings) {}
    pub fn ui(&mut self, ui: &mut Ui, en: bool, _s: &mut Settings) {
        ui.colored_label(
            MUTED,
            tr(
                en,
                "Barvy displeje zatím nejsou na macOS dostupné.",
                "Display colour is not available on macOS yet.",
            ),
        );
    }
}
