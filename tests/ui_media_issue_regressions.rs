use std::collections::HashMap;
use std::time::{Duration, Instant};

use eframe::egui;
use zalo_rust::gui::{
    clamp_progress_fraction, clickable_row_with_bg, hd_cache_key, image_viewer_fetch_exhausted,
    run_bounded_pipe_command, toast_has_leading_icon,
};

#[test]
fn issue215_progress_fraction_is_safely_clamped_and_bars_do_not_animate_overlap() {
    assert_eq!(clamp_progress_fraction(f32::NAN), 0.0);
    assert_eq!(clamp_progress_fraction(f32::INFINITY), 0.0);
    assert_eq!(clamp_progress_fraction(-0.5), 0.0);
    assert!((clamp_progress_fraction(0.37) - 0.37).abs() < 1e-6);
    assert_eq!(clamp_progress_fraction(1.5), 1.0);

    let modals_src = include_str!("../src/gui/modals.rs");
    assert!(
        !modals_src.contains(".animate(true)"),
        "ProgressBar spinner animation overlaps overlay text (#215)"
    );
}

#[test]
fn issue216_toast_leading_icon_detection_prevents_double_dot_and_protruding_bar_removed() {
    assert!(toast_has_leading_icon(
        "✅ Bạn đang sử dụng phiên bản mới nhất (v0.1.4)"
    ));
    assert!(toast_has_leading_icon("  ⚠️ Lỗi kết nối"));
    assert!(toast_has_leading_icon("⏳ Đang tải bản cập nhật…"));
    assert!(toast_has_leading_icon("\u{E001} Đã sao chép"));
    assert!(!toast_has_leading_icon("Đã bỏ ẩn trò chuyện"));
    assert!(!toast_has_leading_icon("   [Nhóm] Tin nhắn mới"));
    assert!(!toast_has_leading_icon(""));

    let modals_src = include_str!("../src/gui/modals.rs");
    assert!(
        !modals_src.contains("max_r.left() - 14.0"),
        "Protruding vertical accent bar in render_toast_overlay must stay removed (#216)"
    );
}

#[test]
fn issue218_clickable_row_label_hover_and_click_never_steals_with_text_cursor() {
    let ctx = egui::Context::default();
    let mut label_rect = egui::Rect::NOTHING;

    let _ = ctx.run(
        egui::RawInput {
            focused: true,
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(400.0, 200.0),
            )),
            ..Default::default()
        },
        |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = clickable_row_with_bg(ui, egui::Color32::DARK_GRAY, 26.0, |ui| {
                    let lr = ui.label("Rời nhóm");
                    label_rect = lr.rect;
                });
            });
        },
    );
    assert_ne!(label_rect, egui::Rect::NOTHING);
    let label_center = label_rect.center();

    let hover_out = ctx.run(
        egui::RawInput {
            focused: true,
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(400.0, 200.0),
            )),
            events: vec![egui::Event::PointerMoved(label_center)],
            ..Default::default()
        },
        |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = clickable_row_with_bg(ui, egui::Color32::DARK_GRAY, 26.0, |ui| {
                    ui.label("Rời nhóm");
                });
            });
        },
    );
    assert_eq!(
        hover_out.platform_output.cursor_icon,
        egui::CursorIcon::PointingHand,
        "hovering directly over row label text must show PointingHand, not Text I-beam (#218)"
    );

    let mut clicked = false;
    for pressed in [true, false] {
        let _ = ctx.run(
            egui::RawInput {
                focused: true,
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(400.0, 200.0),
                )),
                events: vec![egui::Event::PointerButton {
                    pos: label_center,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let resp = clickable_row_with_bg(ui, egui::Color32::DARK_GRAY, 26.0, |ui| {
                        ui.label("Rời nhóm");
                    });
                    if resp.clicked() {
                        clicked = true;
                    }
                });
            },
        );
    }
    assert!(
        clicked,
        "clicking center of label text inside row must fire row.clicked() (#218)"
    );
}

#[test]
fn issue217_image_viewer_exhausted_and_hd_key_canonicalization() {
    let mut failed = HashMap::new();
    let now = Instant::now();

    assert!(!image_viewer_fetch_exhausted(None, "", &failed));
    assert!(!image_viewer_fetch_exhausted(
        Some("hd_1"),
        "thumb_1",
        &failed
    ));

    failed.insert("thumb_1".to_string(), (2, now));
    assert!(!image_viewer_fetch_exhausted(
        Some("hd_1"),
        "thumb_1",
        &failed
    ));
    assert!(!image_viewer_fetch_exhausted(None, "thumb_1", &failed));

    failed.insert("thumb_1".to_string(), (3, now));
    assert!(image_viewer_fetch_exhausted(None, "thumb_1", &failed));
    assert!(!image_viewer_fetch_exhausted(
        Some("hd_1"),
        "thumb_1",
        &failed
    ));

    failed.insert("hd_1".to_string(), (3, now));
    assert!(image_viewer_fetch_exhausted(
        Some("hd_1"),
        "thumb_1",
        &failed
    ));

    assert_eq!(
        hd_cache_key("https://b-f12.zdn.vn/jxl/photo123.jxl?jxlstatus=1"),
        hd_cache_key("https://b-f12.zdn.vn/jpg/photo123.jpg")
    );
}

fn python_executable() -> Option<&'static str> {
    for bin in ["python", "python3"] {
        if std::process::Command::new(bin)
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
        {
            return Some(bin);
        }
    }
    None
}

#[test]
fn issue217_and_245_bounded_pipe_command_avoids_deadlock_and_kills_stalled_children() {
    let Some(py) = python_executable() else {
        return;
    };

    let payload = vec![b'X'; 262_144];
    let mut echo_cmd = std::process::Command::new(py);
    echo_cmd.args([
        "-c",
        "import sys; data = sys.stdin.buffer.read(); sys.stdout.buffer.write(data); sys.stdout.buffer.flush()",
    ]);
    let out = run_bounded_pipe_command(
        &mut echo_cmd,
        Some(&payload),
        Duration::from_secs(5),
        512 * 1024,
    )
    .expect("large duplex pipe must complete without 4KB Windows pipe deadlock");
    assert_eq!(out.len(), payload.len());
    assert_eq!(out, payload);

    let mut stall_cmd = std::process::Command::new(py);
    stall_cmd.args(["-c", "import time; time.sleep(10)"]);
    let started = Instant::now();
    let timed_out = run_bounded_pipe_command(
        &mut stall_cmd,
        None,
        Duration::from_millis(250),
        64 * 1024,
    );
    assert!(timed_out.is_none(), "stalled child must return None");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "timeout kill must reap stalled child promptly (elapsed={:?})",
        started.elapsed()
    );
}
