// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The tray icon and its menu.

use crate::core::{Event, SensorRow, View};
use crate::icons::{self, IconNames};
use ksni::menu::{CheckmarkItem, StandardItem, SubMenu};
use ksni::{Icon, MenuItem, OfflineReason, ToolTip};
use std::ops::Not;

/// More sensors than this go into a submenu, so the rest of the menu stays in place.
const SENSORS_INLINE_MAX: usize = 5;

pub struct Tray {
    pub view: View,
    pub icons: IconNames,
    send: Box<dyn Fn(Event) + Send + Sync>,
}

impl Tray {
    pub fn new(view: View, send: impl Fn(Event) + Send + Sync + 'static) -> Self {
        Self {
            view,
            icons: IconNames::unknown_theme(),
            send: Box::new(send),
        }
    }

    fn sensor_items(&self) -> impl Iterator<Item = MenuItem<Self>> {
        self.view.sensors.iter().map(|sensor| {
            let SensorRow { text, color, route } = sensor;
            let route = route.clone();
            StandardItem {
                label: plain_label(text),
                icon_data: icons::color_dot(color),
                enabled: route.is_empty().not(),
                activate: Box::new(move |tray: &mut Self| {
                    (tray.send)(Event::OpenSensor {
                        route: route.clone(),
                        token: ksni::current_xdg_activation_token(),
                    });
                }),
                ..StandardItem::default()
            }
            .into()
        })
    }

    fn modes_menu(&self) -> MenuItem<Self> {
        let items = self.view.modes.iter().map(|mode| {
            let uid = mode.uid.clone();
            CheckmarkItem {
                label: plain_label(&mode.name),
                checked: self.view.active_mode.as_ref() == Some(&mode.uid),
                activate: Box::new(move |tray: &mut Self| {
                    (tray.send)(Event::ActivateMode(uid.clone()));
                }),
                ..CheckmarkItem::default()
            }
            .into()
        });
        SubMenu {
            label: mnemonic_label(&self.view.texts.modes),
            icon_name: self.icons.modes.clone(),
            enabled: self.view.modes.is_empty().not(),
            submenu: items.collect(),
            ..SubMenu::default()
        }
        .into()
    }

    fn daemons_menu(&self) -> MenuItem<Self> {
        let items = self.view.daemons.iter().map(|(key, name)| {
            let checked = *key == self.view.live_daemon;
            let key = key.clone();
            CheckmarkItem {
                label: plain_label(name),
                checked,
                activate: Box::new(move |tray: &mut Self| {
                    (tray.send)(Event::SwitchDaemon {
                        key: key.clone(),
                        token: ksni::current_xdg_activation_token(),
                    });
                }),
                ..CheckmarkItem::default()
            }
            .into()
        });
        SubMenu {
            label: mnemonic_label(&self.view.texts.daemons),
            icon_name: self.icons.daemons.clone(),
            submenu: items.collect(),
            ..SubMenu::default()
        }
        .into()
    }

    fn item(label: &str, icon_name: &str, event: fn(Option<String>) -> Event) -> MenuItem<Self> {
        StandardItem {
            label: mnemonic_label(label),
            icon_name: icon_name.to_owned(),
            activate: Box::new(move |tray: &mut Self| {
                (tray.send)(event(ksni::current_xdg_activation_token()));
            }),
            ..StandardItem::default()
        }
        .into()
    }
}

impl ksni::Tray for Tray {
    fn id(&self) -> String {
        "CoolerControl".to_owned()
    }

    fn title(&self) -> String {
        "CoolerControl".to_owned()
    }

    fn tool_tip(&self) -> ToolTip {
        ToolTip {
            title: "CoolerControl".to_owned(),
            ..ToolTip::default()
        }
    }

    fn icon_name(&self) -> String {
        if self.view.alert {
            self.icons.tray_alert.clone()
        } else {
            self.icons.tray.clone()
        }
    }

    fn icon_pixmap(&self) -> Vec<Icon> {
        icons::embedded_tray_icon(self.view.alert)
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        (self.send)(Event::ToggleWindow(ksni::current_xdg_activation_token()));
    }

    fn menu_about_to_show(&mut self) {
        (self.send)(Event::MenuOpened);
    }

    fn watcher_online(&self) {
        (self.send)(Event::TrayAvailable(true));
    }

    fn watcher_offline(&self, _reason: OfflineReason) -> bool {
        (self.send)(Event::TrayAvailable(false));
        true
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let texts = &self.view.texts;
        let header_picture = if self.icons.app.is_empty() {
            include_bytes!("../../../packaging/metadata/org.coolercontrol.CoolerControl.png").into()
        } else {
            Vec::new()
        };
        let mut menu = vec![
            StandardItem {
                label: "CoolerControl".to_owned(),
                icon_name: self.icons.app.clone(),
                icon_data: header_picture,
                enabled: false,
                ..StandardItem::default()
            }
            .into(),
            MenuItem::Separator,
        ];
        if self.view.sensors.len() > SENSORS_INLINE_MAX {
            menu.push(
                SubMenu {
                    label: mnemonic_label(&texts.sensors),
                    icon_name: self.icons.sensors.clone(),
                    submenu: self.sensor_items().collect(),
                    ..SubMenu::default()
                }
                .into(),
            );
        } else {
            menu.extend(self.sensor_items());
        }
        menu.push(self.modes_menu());
        menu.push(if self.view.window_shown {
            Self::item(&texts.hide, &self.icons.hide, Event::ToggleWindow)
        } else {
            Self::item(&texts.show, &self.icons.show, Event::ToggleWindow)
        });
        menu.push(
            CheckmarkItem {
                label: mnemonic_label(&texts.mini),
                checked: self.view.use_mini,
                activate: Box::new(|tray: &mut Self| {
                    (tray.send)(Event::ToggleMini(ksni::current_xdg_activation_token()));
                }),
                ..CheckmarkItem::default()
            }
            .into(),
        );
        if self.view.daemons.is_empty().not() {
            menu.push(self.daemons_menu());
        }
        menu.push(Self::item(
            &texts.connection,
            &self.icons.daemons,
            Event::OpenConnections,
        ));
        menu.push(MenuItem::Separator);
        menu.push(Self::item(&texts.quit, &self.icons.quit, |_| Event::Quit));
        menu
    }
}

/// Text from the user. Underscores mark the access key in a tray menu, unless doubled.
fn plain_label(text: &str) -> String {
    text.replace('_', "__")
}

/// Translated text, which marks the access key with Qt's `&`.
fn mnemonic_label(text: &str) -> String {
    let mut label = String::with_capacity(text.len() + 1);
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '&' if chars.peek() == Some(&'&') => {
                chars.next();
                label.push('&');
            }
            '&' => label.push('_'),
            '_' => label.push_str("__"),
            c => label.push(c),
        }
    }
    label
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_use_the_menu_protocols_access_keys() {
        assert_eq!(
            mnemonic_label("&Daemon Connection\u{2026}"),
            "_Daemon Connection\u{2026}"
        );
        assert_eq!(mnemonic_label("Heat && _Noise"), "Heat & __Noise");
        assert_eq!(plain_label("cpu_fan & co"), "cpu__fan & co");
    }
}
