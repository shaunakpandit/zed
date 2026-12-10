use editor::{Addon, Anchor, Editor, GutterIconRenderer};
use gpui::{App, WeakEntity};
use ui::{CommonAnimationExt as _, prelude::*};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mark {
    Running,
    Ran,
    Failed,
}

/// The statements a run came from, marked in their editor's gutter.
pub struct Statements {
    pub editor: WeakEntity<Editor>,
    pub starts: Vec<Anchor>,
}

impl Statements {
    /// Marks each statement, replacing an earlier mark on it; `None` removes the marks.
    pub fn mark(&self, mark: Option<Mark>, cx: &mut App) {
        self.editor
            .update(cx, |editor, cx| {
                let snapshot = editor.buffer().read(cx).snapshot(cx);
                if editor.addon::<RunMarks>().is_none() {
                    editor.register_addon(RunMarks::default());
                }
                let Some(marks) = editor.addon_mut::<RunMarks>() else {
                    return;
                };
                marks.0.retain(|(anchor, _)| {
                    !self
                        .starts
                        .iter()
                        .any(|start| start.cmp(anchor, &snapshot).is_eq())
                });
                if let Some(mark) = mark {
                    marks
                        .0
                        .extend(self.starts.iter().map(|start| (*start, mark)));
                }
                cx.notify();
            })
            .ok();
    }
}

#[derive(Default)]
struct RunMarks(Vec<(Anchor, Mark)>);

impl Addon for RunMarks {
    fn gutter_icons(&self) -> Vec<(Anchor, GutterIconRenderer)> {
        // Newest first: after an edit merges two statements' lines, the newer mark shows.
        self.0
            .iter()
            .rev()
            .map(|&(anchor, mark)| {
                let render: GutterIconRenderer = Box::new(move |_, _| match mark {
                    Mark::Running => Icon::new(IconName::LoadCircle)
                        .size(IconSize::XSmall)
                        .color(Color::Accent)
                        .with_rotate_animation(2)
                        .into_any_element(),
                    Mark::Ran => Icon::new(IconName::Check)
                        .size(IconSize::XSmall)
                        .color(Color::Success)
                        .into_any_element(),
                    Mark::Failed => Icon::new(IconName::XCircle)
                        .size(IconSize::XSmall)
                        .color(Color::Error)
                        .into_any_element(),
                });
                (anchor, render)
            })
            .collect()
    }

    fn to_any(&self) -> &dyn std::any::Any {
        self
    }

    fn to_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(self)
    }
}
