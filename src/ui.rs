use std::{
    ops::Range,
    sync::{Arc, LazyLock},
};

use gpui::{
    App, ClickEvent, Context, Div, ElementId, ExternalPaths, FontWeight, Hsla, Image, ImageFormat,
    SharedString, Stateful, Window, div, img, linear_color_stop, linear_gradient, prelude::*, px,
    rgb, uniform_list,
};

use super::{Compressor, Entry, FileResult, Mode, Picker, Quality, format_bytes};

#[cfg(target_os = "macos")]
const MONO_FONT: &str = "Menlo";
#[cfg(target_os = "windows")]
const MONO_FONT: &str = "Consolas";
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
const MONO_FONT: &str = "monospace";

// White surfaces with Catppuccin Latte accents.
const WHITE: u32 = 0xffffff;
const CANVAS: u32 = 0xf8f9fc;
const WELL: u32 = 0xeff1f5;
const BORDER: u32 = 0xe1e4ec;
const CONTROL_BORDER: u32 = 0xccd0da;
const FOCUS_FILL: u32 = 0xe5e4ff;
const DISABLED: u32 = 0x7c7f93;
const MUTED: u32 = 0x5c5f77;
const INK: u32 = 0x30354e;
const ACCENT: u32 = 0x5842bd;
const ACCENT_HOVER: u32 = 0x47349e;
const SUCCESS: u32 = 0x276825;
const CAUTION: u32 = 0x8d4914;
const RED: u32 = 0xd20f39;

const SIZE_WIDTH: f32 = 76.;
const RATE_WIDTH: f32 = 74.;
const ACTION_WIDTH: f32 = 36.;

static TOOLBAR_ICON: LazyLock<Arc<Image>> = LazyLock::new(|| {
    Arc::new(Image::from_bytes(
        ImageFormat::Png,
        include_bytes!("../assets/ToolbarIcon.png").to_vec(),
    ))
});

impl Render for Compressor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .flex_col()
            .text_color(rgb(INK))
            .bg(rgb(CANVAS))
            .when(cfg!(target_os = "macos"), |root| root.pt(px(26.)))
            .on_drop(cx.listener(|view, paths: &ExternalPaths, _, cx| {
                view.add_paths(paths.paths().to_vec(), 0, cx);
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_4()
                    .px_6()
                    .pt_3()
                    .pb_3()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(img(Arc::clone(&TOOLBAR_ICON)).size(px(48.)))
                            .child(title("图片压缩器", 24.)),
                    )
                    .child(value_tag("输出 WebP")),
            )
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .gap_4()
                    .px_6()
                    .pb_4()
                    .child(self.queue(cx))
                    .child(self.settings(window, cx)),
            )
            .child(self.footer())
    }
}

impl Compressor {
    fn queue(&self, cx: &Context<Self>) -> impl IntoElement {
        let count = self.entries.len();
        let bytes = self.total_bytes;
        let can_edit = !self.busy;
        card()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .px_4()
                    .py_3()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(title("图片队列", 16.))
                            .when(count > 0, |row| {
                                row.child(muted(format!("{count} 张 · {}", format_bytes(bytes))))
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .justify_end()
                            .gap_2()
                            .child(button(
                                "添加图片",
                                ButtonStyle::Secondary,
                                can_edit,
                                cx.listener(|view, _, _, cx| view.pick(Picker::Files, cx)),
                            ))
                            .child(button(
                                "添加文件夹",
                                ButtonStyle::Secondary,
                                can_edit,
                                cx.listener(|view, _, _, cx| view.pick(Picker::Folder, cx)),
                            ))
                            .child(
                                button(
                                    "粘贴路径",
                                    ButtonStyle::Secondary,
                                    can_edit,
                                    cx.listener(|view, _, _, cx| view.paste_paths(cx)),
                                )
                                .when(can_edit, |button| button.text_color(rgb(ACCENT))),
                            )
                            .when(count > 0, |row| {
                                row.child(button(
                                    "清空",
                                    ButtonStyle::Quiet,
                                    can_edit,
                                    cx.listener(|view, _, _, cx| {
                                        view.entries.clear();
                                        view.refresh_summary();
                                        view.refresh_destination_exists(cx);
                                        view.message.clear();
                                        cx.notify();
                                    }),
                                ))
                            }),
                    ),
            )
            .map(|queue| {
                if count == 0 {
                    return queue.child(empty_queue());
                }
                queue
                    .child(
                        columns()
                            .h(px(34.))
                            .bg(rgb(WELL))
                            .border_y_1()
                            .border_color(rgb(BORDER))
                            .child(muted("文件").flex_1())
                            .child(column("原始大小", SIZE_WIDTH).text_color(rgb(MUTED)))
                            .child(column("输出大小", SIZE_WIDTH).text_color(rgb(MUTED)))
                            .child(column("压缩率", RATE_WIDTH).text_color(rgb(MUTED)))
                            .child(div().w(px(ACTION_WIDTH)).flex_shrink_0()),
                    )
                    .child(
                        uniform_list(
                            "queue",
                            count,
                            cx.processor(|view, visible: Range<usize>, _, cx| {
                                visible
                                    .map(|index| view.file_row(index, &view.entries[index], cx))
                                    .collect()
                            }),
                        )
                        .flex_1()
                        .min_h_0()
                        .w_full(),
                    )
            })
    }

    fn file_row(&self, index: usize, entry: &Entry, cx: &Context<Self>) -> Stateful<Div> {
        let name = entry.path.file_name().unwrap_or_default().to_string_lossy();
        let extension = entry
            .path
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or("图像")
            .to_uppercase();
        let (detail, detail_color, original, output, rate) = match &entry.result {
            Some(FileResult::Processed {
                output,
                mode,
                original_bytes,
                output_bytes,
            }) => {
                let name = output.file_name().unwrap_or_default().to_string_lossy();
                let mode = match mode {
                    Mode::Lossy(quality) => format!("有损 · 质量 {quality}"),
                    Mode::NearLossless => "近无损".to_string(),
                    Mode::Lossless => "无损".to_string(),
                };
                (
                    format!("{name} · {mode}"),
                    MUTED,
                    *original_bytes,
                    Some(*output_bytes),
                    Reduction::between(*original_bytes, *output_bytes),
                )
            }
            Some(FileResult::Skipped { reason }) => {
                (reason.clone(), MUTED, entry.bytes, None, None)
            }
            Some(FileResult::Failed { reason }) => {
                (format!("失败 · {reason}"), RED, entry.bytes, None, None)
            }
            None => ("等待压缩".to_string(), MUTED, entry.bytes, None, None),
        };
        let reveal_target = match &entry.result {
            Some(FileResult::Processed { output, .. }) => Some(output.clone()),
            _ => None,
        };
        columns()
            .id(("file", index))
            .w_full()
            .h(px(58.))
            .border_b_1()
            .border_color(rgb(BORDER))
            .hover(|row| row.bg(rgb(CANVAS)))
            .child(
                div()
                    .id(("file-info", index))
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_2()
                    .when_some(reveal_target, |info, path| {
                        info.cursor_pointer()
                            .on_click(move |_, _, cx| cx.reveal_path(&path))
                    })
                    .child(
                        div()
                            .w(px(40.))
                            .h(px(32.))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_md()
                            .bg(tint(ACCENT))
                            .text_color(rgb(ACCENT))
                            .text_size(px(9.))
                            .font_weight(FontWeight::BOLD)
                            .overflow_hidden()
                            .child(extension),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(title(name.into_owned(), 13.).truncate())
                            .child(muted(detail).text_color(rgb(detail_color)).truncate()),
                    ),
            )
            .child(column(format_bytes(original), SIZE_WIDTH))
            .child(column(
                output.map_or_else(|| "—".to_string(), format_bytes),
                SIZE_WIDTH,
            ))
            .child(
                div()
                    .w(px(RATE_WIDTH))
                    .flex_shrink_0()
                    .flex()
                    .justify_end()
                    .child(
                        if matches!(&entry.result, Some(FileResult::Skipped { .. })) {
                            badge("已跳过", RED)
                        } else {
                            rate.map_or_else(|| muted("—"), Reduction::badge)
                        },
                    ),
            )
            .child(
                button_with_id(
                    ("remove", index),
                    "移除",
                    ButtonStyle::Quiet,
                    !self.busy,
                    cx.listener(move |view, _, _, cx| {
                        view.entries.remove(index);
                        view.refresh_summary();
                        view.refresh_destination_exists(cx);
                        view.message.clear();
                        cx.notify();
                    }),
                )
                .w(px(ACTION_WIDTH))
                .px_0(),
            )
    }

    fn settings(&self, window: &Window, cx: &Context<Self>) -> impl IntoElement {
        let can_edit = !self.busy;
        let editing = self.threshold_focus.is_focused(window);
        let show_caret =
            can_edit && editing && window.is_window_active() && self.threshold_caret_visible;
        let destination = self.destination();
        let controls = div()
            .p_4()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .gap_4()
            .child(title("压缩设置", 16.))
            .child(div().flex().gap_2().children(Quality::OPTIONS.map(
                |(preset, label, description)| self.preset_card(preset, label, description, cx),
            )))
            .child(
                div().flex().flex_col().gap_2().child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(title("跳过小于", 12.))
                                .child(muted("自动跳过 GIF 和 Android .9.png")),
                        )
                        .child(
                            div()
                                .id("threshold")
                                .track_focus(&self.threshold_focus)
                                .flex()
                                .items_center()
                                .gap_2()
                                .px_2()
                                .h(px(29.))
                                .min_w(px(56.))
                                .rounded_md()
                                .border_1()
                                .border_color(rgb(if editing { ACCENT } else { CONTROL_BORDER }))
                                .bg(rgb(CANVAS))
                                .when(can_edit, |input| input.cursor_text())
                                .on_click(cx.listener(|view, _, window, cx| {
                                    if !view.busy {
                                        view.threshold_focus.focus(window);
                                        view.replace_threshold = true;
                                        view.restart_threshold_caret(window, cx);
                                    }
                                }))
                                .on_mouse_down_out(cx.listener(|view, _, window, _| {
                                    if view.threshold_focus.is_focused(window) {
                                        window.blur();
                                    }
                                }))
                                .on_key_down(cx.listener(Self::edit_threshold))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .child(
                                            title(
                                                if self.threshold.is_empty() && !editing {
                                                    "0".to_string()
                                                } else {
                                                    self.threshold.clone()
                                                },
                                                12.,
                                            )
                                            .when(editing && self.replace_threshold, |text| {
                                                text.bg(rgb(FOCUS_FILL))
                                            }),
                                        )
                                        .child(
                                            div()
                                                .w(px(1.))
                                                .h(px(14.))
                                                .when(show_caret, |caret| caret.bg(rgb(ACCENT))),
                                        ),
                                )
                                .child(muted("KB")),
                        ),
                ),
            )
            .child(
                div()
                    .border_t_1()
                    .border_color(rgb(BORDER))
                    .pt_3()
                    .child(field(
                        "输出位置",
                        segments().children([(false, "指定目录"), (true, "原地覆盖")].map(
                            |(in_place, label)| {
                                button(
                                    label,
                                    ButtonStyle::Segment(self.in_place == in_place),
                                    can_edit,
                                    cx.listener(move |view, _, _, cx| {
                                        view.in_place = in_place;
                                        view.refresh_destination_exists(cx);
                                        cx.notify();
                                    }),
                                )
                                .flex_1()
                            },
                        )),
                    )),
            )
            .map(|panel| {
                if self.in_place {
                    panel.child(
                        muted("在原目录写入 WebP，转换成功后移除原文件。").text_color(rgb(CAUTION)),
                    )
                } else {
                    let path = destination.as_deref().map_or_else(
                        || "首张图片旁的 WebP 文件夹".into(),
                        |path| path.display().to_string(),
                    );
                    panel.child(
                        div()
                            .p_2()
                            .rounded_md()
                            .bg(rgb(CANVAS))
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(muted(path).truncate())
                            .child(
                                div()
                                    .flex()
                                    .gap_2()
                                    .child(button(
                                        "选择目录",
                                        ButtonStyle::Secondary,
                                        can_edit,
                                        cx.listener(|view, _, _, cx| {
                                            view.pick(Picker::Destination, cx)
                                        }),
                                    ))
                                    .when_some(
                                        destination.filter(|dir| {
                                            self.destination_exists
                                                && self.checked_destination.as_ref() == Some(dir)
                                        }),
                                        |row, dir| {
                                            row.child(button(
                                                "显示目录",
                                                ButtonStyle::Quiet,
                                                can_edit,
                                                move |_, _, cx| cx.reveal_path(&dir),
                                            ))
                                        },
                                    ),
                            ),
                    )
                }
            });

        card()
            .w(px(306.))
            .min_h_0()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(
                div()
                    .id("settings")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .child(controls),
            )
            .child(
                div().p_4().border_t_1().border_color(rgb(BORDER)).child(
                    if self.cancel.is_some() {
                        button(
                            if self.cancelling {
                                "正在取消…"
                            } else {
                                "取消压缩"
                            },
                            ButtonStyle::Secondary,
                            !self.cancelling,
                            cx.listener(|view, _, _, cx| view.cancel_batch(cx)),
                        )
                    } else {
                        button(
                            if self.busy {
                                "读取中…"
                            } else {
                                "开始压缩"
                            },
                            ButtonStyle::Primary,
                            can_edit && !self.entries.is_empty(),
                            cx.listener(|view, _, window, cx| {
                                window.blur();
                                view.start(cx);
                            }),
                        )
                    }
                    .w_full()
                    .h(px(38.)),
                ),
            )
    }

    fn preset_card(
        &self,
        preset: Quality,
        label: &'static str,
        description: &'static str,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let selected = self.perceptual_quality == preset;
        div()
            .id(label)
            .flex_1()
            .min_w_0()
            .p_3()
            .flex()
            .flex_col()
            .gap_1()
            .border_1()
            .border_color(rgb(if selected { ACCENT } else { BORDER }))
            .rounded_lg()
            .bg(if selected {
                tint(ACCENT)
            } else {
                rgb(WHITE).into()
            })
            .child(title(label, 13.).when(selected, |text| text.text_color(rgb(ACCENT))))
            .child(muted(description).truncate())
            .when(!self.busy, |card| {
                card.cursor_pointer()
                    .hover(|style| style.border_color(rgb(ACCENT)))
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.perceptual_quality = preset;
                        cx.notify();
                    }))
            })
    }

    fn footer(&self) -> impl IntoElement {
        let stats = &self.stats;
        let progress = (self.cancel.is_some() && self.total_to_process > 0)
            .then(|| (self.processed_count as f32 / self.total_to_process as f32).clamp(0., 1.));
        let status = if !self.message.is_empty() {
            if self.cancel.is_some() && stats.completed + stats.skipped + stats.failed > 0 {
                format!(
                    "{} · 已转换 {} · 跳过 {} · 失败 {}",
                    self.message, stats.completed, stats.skipped, stats.failed
                )
            } else {
                self.message.clone()
            }
        } else if stats.completed + stats.skipped + stats.failed > 0 {
            format!(
                "已转换 {} · 跳过 {} · 失败 {}",
                stats.completed, stats.skipped, stats.failed
            )
        } else if self.entries.is_empty() {
            "等待添加图片".to_string()
        } else {
            format!("{} 张图片待处理", self.entries.len())
        };

        div()
            .bg(rgb(WHITE))
            .border_t_1()
            .border_color(rgb(BORDER))
            .flex()
            .flex_col()
            .when_some(progress, |footer, ratio| {
                footer.child(
                    div()
                        .w_full()
                        .h(px(3.))
                        .bg(rgb(WELL))
                        .child(div().h_full().w(gpui::relative(ratio)).bg(rgb(ACCENT))),
                )
            })
            .child(
                div()
                    .px_6()
                    .py_3()
                    .min_h(px(52.))
                    .flex()
                    .items_center()
                    .gap_4()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(title(status, 13.).truncate())
                            .when(stats.completed > 0, |status| {
                                status.child(muted(format!(
                                    "{} → {}",
                                    format_bytes(stats.original),
                                    format_bytes(stats.output),
                                )))
                            }),
                    )
                    .when_some(
                        Reduction::between(stats.original, stats.output),
                        |bar, rate| {
                            bar.child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(muted("总压缩率"))
                                    .child(rate.badge()),
                            )
                        },
                    ),
            )
    }
}

fn empty_queue() -> Div {
    div().flex_1().min_h_0().p_4().pt_0().flex().child(
        div()
            .flex_1()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_3()
            .rounded_xl()
            .border_1()
            .border_dashed()
            .border_color(rgb(CONTROL_BORDER))
            .bg(linear_gradient(
                140.,
                linear_color_stop(rgb(CANVAS), 0.),
                linear_color_stop(rgb(WHITE), 1.),
            ))
            .child(
                div()
                    .size(px(52.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(tint(ACCENT))
                    .rounded_xl()
                    .text_size(px(26.))
                    .text_color(rgb(ACCENT))
                    .child("↓"),
            )
            .child(title("拖入图片或文件夹", 17.)),
    )
}

#[derive(Default)]
pub(super) struct BatchStats {
    pub(super) completed: usize,
    pub(super) skipped: usize,
    pub(super) failed: usize,
    pub(super) original: u64,
    pub(super) output: u64,
}

impl BatchStats {
    pub(super) fn from_entries(entries: &[Entry]) -> Self {
        let mut stats = Self::default();
        for result in entries.iter().filter_map(|entry| entry.result.as_ref()) {
            stats.record(result);
        }
        stats
    }

    pub(super) fn record(&mut self, result: &FileResult) {
        match result {
            FileResult::Processed {
                original_bytes,
                output_bytes,
                ..
            } => {
                self.completed += 1;
                self.original += original_bytes;
                self.output += output_bytes;
            }
            FileResult::Skipped { .. } => self.skipped += 1,
            FileResult::Failed { .. } => self.failed += 1,
        }
    }
}

struct Reduction(f64);

impl Reduction {
    fn between(original: u64, output: u64) -> Option<Self> {
        if original == 0 {
            return None;
        }
        Some(Self(
            (original as f64 - output as f64) / original as f64 * 100.,
        ))
    }

    fn label_and_color(&self) -> (String, u32) {
        if self.0 >= 0.05 {
            (format!("−{:.1}%", self.0), SUCCESS)
        } else if self.0 <= -0.05 {
            (format!("+{:.1}%", -self.0), CAUTION)
        } else {
            ("0.0%".to_string(), MUTED)
        }
    }

    fn badge(self) -> Div {
        let (label, foreground) = self.label_and_color();
        badge(label, foreground).font_family(MONO_FONT)
    }
}

fn tint(color: u32) -> Hsla {
    Hsla::from(rgb(color)).opacity(0.08)
}

fn badge(label: impl Into<SharedString>, color: u32) -> Div {
    div()
        .px_2()
        .py(px(3.))
        .rounded_full()
        .bg(tint(color))
        .text_color(rgb(color))
        .text_size(px(11.))
        .font_weight(FontWeight::SEMIBOLD)
        .child(label.into())
}

fn card() -> Div {
    div()
        .bg(rgb(WHITE))
        .rounded_xl()
        .border_1()
        .border_color(rgb(BORDER))
}

fn title(text: impl Into<SharedString>, font_size: f32) -> Div {
    div()
        .text_size(px(font_size))
        .font_weight(FontWeight::SEMIBOLD)
        .child(text.into())
}

fn muted(text: impl Into<SharedString>) -> Div {
    div()
        .text_size(px(11.))
        .text_color(rgb(MUTED))
        .child(text.into())
}

fn value_tag(text: &'static str) -> Div {
    muted(text)
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(rgb(ACCENT))
        .bg(tint(ACCENT))
        .rounded_md()
        .px_2()
        .py_1()
}

fn field(label: &'static str, control: impl IntoElement) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(title(label, 12.))
        .child(control)
}

fn segments() -> Div {
    div().flex().gap_1().p(px(3.)).rounded_lg().bg(rgb(WELL))
}

fn columns() -> Div {
    div().flex().items_center().gap_2().px_4()
}

fn column(text: impl Into<SharedString>, width: f32) -> Div {
    div()
        .w(px(width))
        .flex_shrink_0()
        .text_right()
        .text_size(px(11.))
        .child(text.into())
}

#[derive(Clone, Copy)]
enum ButtonStyle {
    Primary,
    Secondary,
    Quiet,
    Segment(bool),
}

fn button(
    label: &'static str,
    style: ButtonStyle,
    enabled: bool,
    click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    button_with_id(label, label, style, enabled, click)
}

fn button_with_id(
    id: impl Into<ElementId>,
    label: &'static str,
    style: ButtonStyle,
    enabled: bool,
    click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let (background, foreground, border, hover) = match style {
        ButtonStyle::Primary => (ACCENT, WHITE, ACCENT, ACCENT_HOVER),
        ButtonStyle::Secondary => (WHITE, INK, CONTROL_BORDER, WELL),
        ButtonStyle::Quiet => (WHITE, MUTED, WHITE, WELL),
        ButtonStyle::Segment(true) => (WHITE, ACCENT, CONTROL_BORDER, CANVAS),
        ButtonStyle::Segment(false) => (WELL, MUTED, WELL, BORDER),
    };
    let (background, foreground, border) = if enabled {
        (background, foreground, border)
    } else if matches!(style, ButtonStyle::Primary) {
        (BORDER, DISABLED, BORDER)
    } else {
        (background, DISABLED, border)
    };
    div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .px_3()
        .h(px(30.))
        .rounded_md()
        .when(!matches!(style, ButtonStyle::Quiet), |button| {
            button
                .border_1()
                .border_color(rgb(border))
                .bg(rgb(background))
        })
        .text_color(rgb(foreground))
        .text_size(px(12.))
        .font_weight(FontWeight::SEMIBOLD)
        .child(label)
        .when(enabled, |button| {
            button
                .cursor_pointer()
                .hover(move |style| style.bg(rgb(hover)))
                .on_click(click)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_reduction_uses_converted_bytes_and_excludes_skips() {
        let entry = |original_bytes, output_bytes| Entry {
            path: "image.png".into(),
            bytes: original_bytes,
            result: Some(FileResult::Processed {
                output: "image.webp".into(),
                mode: Mode::Lossless,
                original_bytes,
                output_bytes,
            }),
        };
        let entries = [
            entry(100, 90),
            entry(900, 450),
            Entry {
                path: "animation.gif".into(),
                bytes: 1000,
                result: Some(FileResult::Skipped {
                    reason: "GIF".to_string(),
                }),
            },
        ];
        let stats = BatchStats::from_entries(&entries);
        let rate = Reduction::between(stats.original, stats.output).unwrap();

        assert_eq!((stats.completed, stats.skipped), (2, 1));
        assert_eq!(rate.label_and_color().0, "−46.0%");
    }

    #[test]
    fn percentage_shows_growth_and_handles_missing_original_size() {
        assert_eq!(
            Reduction::between(100, 125).unwrap().label_and_color().0,
            "+25.0%"
        );
        assert_eq!(
            Reduction::between(100, 100).unwrap().label_and_color().0,
            "0.0%"
        );
        assert!(Reduction::between(0, 10).is_none());
    }
}
