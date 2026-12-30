//! `FileChooser`: a file asked of whoever shows the window, rather than of
//! the machine the program runs on (`docs/UI-FRAMEWORK.md` §4.14).
//!
//! `Fx.Controls`' `FileDialog` has one. On a desktop nobody answers it
//! (`hosted` is false) and the dialog shows the folders itself. A page
//! answers with the browser's own chooser: the person's files are on their
//! machine, which the program cannot read, so the file they choose is sent
//! to it, and the program gets the path of what came.

use std::rc::Rc;

use crate::item::{ItemId, Kind};
use crate::signal::SignalId;
use crate::ui::{Prop, Ui};
use crate::value::Value;

/// A `FileChooser`'s own properties and signals.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileChooserProps {
    /// Whether a file is asked for now.
    pub active: Prop<bool>,
    /// What for, in words.
    pub title: Prop<Rc<str>>,
    /// The pattern it must match, as a `FolderListModel`'s; empty for any.
    pub accept: Prop<Rc<str>>,
    /// Whether it is a file to write rather than to read.
    pub saving: Prop<bool>,
    /// The name offered for a file to write.
    pub save_name: Prop<Rc<str>>,
    /// Whether whoever shows the window answers (read only): what asks
    /// shows nothing of its own then.
    pub hosted: Prop<bool>,
    /// The file is at `path`; for one to write, that is where to.
    pub chosen: SignalId,
    /// None will be.
    pub cancelled: SignalId,
}

/// A file asked for ([`Ui::file_request`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileRequest {
    /// The `FileChooser` that asks.
    pub item: ItemId,
    /// What for, in words.
    pub title: Rc<str>,
    /// The pattern it must match; empty for any.
    pub accept: Rc<str>,
    /// Whether it is to be written.
    pub saving: bool,
    /// The name offered for it then.
    pub save_name: Rc<str>,
}

impl Ui {
    /// A new `FileChooser`'s properties.
    pub(crate) fn file_chooser_props(&mut self) -> FileChooserProps {
        let props = FileChooserProps {
            active: self.prop(false),
            title: self.prop(Rc::<str>::from("")),
            accept: self.prop(Rc::<str>::from("")),
            saving: self.prop(false),
            save_name: self.prop(Rc::<str>::from("")),
            hosted: self.prop(false),
            chosen: self.new_signal(),
            cancelled: self.new_signal(),
        };
        let hosted = self.files_hosted;
        props.hosted.bind(self, move |ui| ui.get(hosted));
        props
    }

    /// A `FileChooser`'s own properties.
    #[must_use]
    pub fn file_chooser(&self, item: ItemId) -> Option<FileChooserProps> {
        match self.kind(item)? {
            Kind::FileChooser(props) => Some(props),
            _ => None,
        }
    }

    /// Say that whoever shows the window answers `FileChooser`s, or no
    /// longer does.
    pub fn host_files(&mut self, hosted: bool) {
        self.files_hosted.set(self, hosted);
    }

    /// The file asked for now, of the newest `FileChooser` that asks.
    pub fn file_request(&mut self) -> Option<FileRequest> {
        let kept: Vec<ItemId> = self
            .choosers
            .iter()
            .copied()
            .filter(|item| self.exists(*item))
            .collect();
        self.choosers.clone_from(&kept);
        for item in kept.into_iter().rev() {
            if let Some(props) = self.file_chooser(item)
                && self.get(props.active)
            {
                return Some(FileRequest {
                    item,
                    title: self.get(props.title),
                    accept: self.get(props.accept),
                    saving: self.get(props.saving),
                    save_name: self.get(props.save_name),
                });
            }
        }
        None
    }

    /// Answer the `FileChooser` `item`: the file is at `path`.
    pub fn file_chosen(&mut self, item: ItemId, path: &str) {
        if let Some(props) = self.file_chooser(item) {
            self.emit(props.chosen, vec![Value::Str(Rc::from(path))]);
        }
    }

    /// Answer it: none was chosen.
    pub fn file_cancelled(&mut self, item: ItemId) {
        if let Some(props) = self.file_chooser(item) {
            self.emit(props.cancelled, Vec::new());
        }
    }
}
