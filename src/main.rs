#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod config;
mod directory;
mod engine;
mod failure;
mod i18n;
mod output;
mod power;
mod session;
mod tree;
mod validation;

use app::PackCopyApp;
use config::AppConfig;
use eframe::egui;
use i18n::tr;
use std::fs;
use std::sync::Arc;

fn main() -> eframe::Result<()> {
    let initial_lang = AppConfig::load().effective_lang();
    let title = format!(
        "PackCopy v{} — {}",
        env!("CARGO_PKG_VERSION"),
        tr(initial_lang).window_subtitle
    );
    let mut viewport = egui::ViewportBuilder::default()
        .with_title(title)
        .with_inner_size([1180.0, 740.0])
        .with_min_inner_size([840.0, 520.0]);

    if let Ok(icon) = eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon.png")) {
        viewport = viewport.with_icon(Arc::new(icon));
    }

    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "PackCopy",
        options,
        Box::new(|cc| {
            setup_cjk_fonts(&cc.egui_ctx);
            cc.egui_ctx.style_mut(|style| {
                style.spacing.scroll = egui::style::ScrollStyle::solid();
            });
            Ok(Box::new(PackCopyApp::new()))
        }),
    )
}

fn setup_cjk_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    egui_phosphor::add_to_fonts(&mut fonts, egui_phosphor::Variant::Regular);

    #[cfg(windows)]
    let candidates = [
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\msyh.ttf",
        r"C:\Windows\Fonts\simhei.ttf",
        r"C:\Windows\Fonts\simsun.ttc",
    ];

    #[cfg(target_os = "macos")]
    let candidates = [
        "/System/Library/Fonts/PingFang.ttc",
        "/System/Library/Fonts/STHeiti Light.ttc",
        "/System/Library/Fonts/Hiragino Sans GB.ttc",
    ];

    #[cfg(all(unix, not(target_os = "macos")))]
    let candidates = [
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc",
        "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
        "/usr/share/fonts/truetype/droid/DroidSansFallbackFull.ttf",
    ];

    for path in candidates {
        if let Ok(bytes) = fs::read(path) {
            fonts.font_data.insert(
                "cjk_font".to_owned(),
                Arc::new(egui::FontData::from_owned(bytes)),
            );
            if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
                family.push("cjk_font".to_owned());
            }
            if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Monospace) {
                family.push("cjk_font".to_owned());
            }
            break;
        }
    }

    ctx.set_fonts(fonts);
}
