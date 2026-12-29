//! Changes to the disk of a machine that is off, which take a while: a copy of the machine, and
//! a larger disk.

use iced::widget::{button, column, container, progress_bar, row, text, text_input};
use iced::{Alignment, Element, Length};
use ordovm_lab::Machines;
use ordovm_lab::linux::{key, vm_name};
use std::sync::{Arc, Mutex};

use crate::{App, Message, look};

#[derive(Debug, Clone)]
pub enum ChangeMessage {
    /// Ask how a copy of the machine is to be called.
    Clone(String),
    Name(String),
    Copy,
    Cancel,
}

type Outcome = Arc<Mutex<Option<Result<(), String>>>>;

struct Work {
    key: String,
    /// What the page says meanwhile.
    doing: String,
    done: String,
    /// The new machine, whose page opens afterwards.
    new: Option<String>,
    progress: Arc<Mutex<(u64, u64)>>,
    outcome: Outcome,
}

#[derive(Default)]
pub struct Changes {
    /// The machine that is to be copied, and the name of the copy.
    asked: Option<(String, String)>,
    work: Option<Work>,
}

impl Changes {
    /// Whether the machine cannot be used now.
    pub fn is_busy(&self, key: &str) -> bool {
        self.work.as_ref().is_some_and(|work| work.key == key)
    }
}

impl App {
    pub(crate) fn update_changes(&mut self, message: ChangeMessage) {
        match message {
            ChangeMessage::Clone(key) => {
                let name = vm_name(&key).unwrap_or(&key);
                let free = |name: &String| self.spec(name).is_none() && self.vm(&ordovm_lab::linux::key(name)).is_none();
                let copy = std::iter::once(format!("{name}-copy")).chain((2..).map(|n| format!("{name}-copy{n}"))).find(free);
                self.changes.asked = copy.map(|copy| (key, copy));
            }
            ChangeMessage::Name(name) => {
                if let Some(asked) = &mut self.changes.asked {
                    asked.1 = name;
                }
            }
            ChangeMessage::Cancel => self.changes.asked = None,
            ChangeMessage::Copy => {
                let Some((from, to)) = self.changes.asked.take() else { return };
                let to = to.trim().to_string();
                let new = if vm_name(&from).is_some() { key(&to) } else { to.clone() };
                let source = from.clone();
                let done = format!("`{to}` is a copy of `{}`.", vm_name(&from).unwrap_or(&from));
                self.change(from, "Copying the machine…".into(), done, Some(new), move |machines, progress| {
                    match vm_name(&source) {
                        Some(vm) => machines.vms.as_ref().ok_or("no Linux VMs")?.clone_vm(vm, &to, progress).map(drop),
                        None => machines.devices.clone_device(&source, &to, progress).map(drop).map_err(|e| e.to_string()),
                    }
                });
            }
        }
    }

    pub(crate) fn grow_disk(&mut self, machine: String, gib: u32) {
        let name = vm_name(&machine).unwrap_or(&machine);
        let (doing, done) = (format!("Making the disk {gib} GB large…"), format!("The disk of `{name}` has {gib} GB now."));
        let key = machine.clone();
        self.change(machine, doing, done, None, move |machines, _| match vm_name(&key) {
            Some(vm) => machines.vms.as_ref().ok_or("no Linux VMs")?.grow_disk(vm, gib.into()),
            None => machines.devices.grow_disk(&key, gib.into()).map_err(|e| e.to_string()),
        });
    }

    fn change(
        &mut self,
        key: String,
        doing: String,
        done: String,
        new: Option<String>,
        work: impl FnOnce(&Machines, &mut dyn FnMut(u64, u64)) -> Result<(), String> + Send + 'static,
    ) {
        if self.changes.work.is_some() {
            self.notice = Some("One machine after the other: wait until the last change is done.".into());
            return;
        }
        self.notice = None;
        let (progress, outcome) = (Arc::new(Mutex::new((0, 1))), Outcome::default());
        self.changes.work = Some(Work { key, doing, done, new, progress: progress.clone(), outcome: outcome.clone() });
        let machines = self.machines();
        std::thread::spawn(move || {
            let mut report = |done, total| *progress.lock().unwrap_or_else(|e| e.into_inner()) = (done, total);
            let result = work(&machines, &mut report);
            *outcome.lock().unwrap_or_else(|e| e.into_inner()) = Some(result);
        });
    }

    /// Notice that a change is done; called again and again.
    pub(crate) fn follow_changes(&mut self) {
        let outcome = self.changes.work.as_ref().and_then(|w| w.outcome.lock().unwrap_or_else(|e| e.into_inner()).take());
        let Some(result) = outcome else { return };
        let Some(work) = self.changes.work.take() else { return };
        self.reload();
        self.notice = Some(match result {
            Ok(()) => {
                // Not while somebody is busy with something else.
                if let Some(new) = work.new.filter(|_| self.selected.as_ref() == Some(&work.key)) {
                    self.select(new);
                }
                work.done
            }
            Err(e) => e,
        });
    }

    /// What happens to the machine, or the question for the name of its copy.
    pub(crate) fn changes_view(&self, key: &str) -> Option<Element<'_, Message>> {
        if let Some(work) = self.changes.work.as_ref().filter(|work| work.key == key) {
            let (done, total) = *work.progress.lock().unwrap_or_else(|e| e.into_inner());
            let bar = work.new.is_some().then(|| progress_bar(0.0..=1.0, done as f32 / total.max(1) as f32).girth(8));
            return Some(column![text(&work.doing).size(13).color(look::ORANGE_DARK)].push(bar).spacing(6).into());
        }
        let (_, name) = self.changes.asked.as_ref().filter(|(from, _)| from == key)?;
        let copy = (!name.trim().is_empty()).then_some(Message::Changes(ChangeMessage::Copy));
        let field = text_input("Name of the copy", name).on_input(|name| Message::Changes(ChangeMessage::Name(name)));
        let question = row![
            text("Name of the copy").size(13),
            field.on_submit_maybe(copy.clone()).size(13).width(Length::Fill),
            button(text("Cancel").size(13)).style(look::plain_button).on_press(Message::Changes(ChangeMessage::Cancel)),
            button(text("Copy it").size(13)).style(look::main_button).on_press_maybe(copy),
        ];
        Some(container(question.spacing(8).align_y(Alignment::Center)).padding(10).style(look::alert).into())
    }
}
