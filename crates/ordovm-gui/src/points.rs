//! The restore points on the page of a machine: make one, go back to one, remove one.

use iced::widget::{button, column, container, row, space, text, text_input};
use iced::{Alignment, Element, Length, Task};
use ordovm_lab::{LabClient, LabError, linux};
use ordovm_vmm::points::{Point, PointList};
use std::sync::{Arc, Mutex};

use crate::host::Status;
use crate::look::{self, Icon, icon};
use crate::{App, Message, util};

#[derive(Debug, Clone)]
pub enum PointMessage {
    /// Ask for the name of a new one.
    New,
    Name(String),
    Add,
    GoBack(u32),
    Remove(u32),
    Confirm,
    Cancel,
}

/// What waits for an answer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum Asked {
    #[default]
    Nothing,
    Name(String),
    GoBack(u32),
    Remove(u32),
}

type Outcome = Arc<Mutex<Option<Result<(), LabError>>>>;

/// Something that the service does at the moment.
struct Work {
    key: String,
    /// What the page says meanwhile.
    doing: &'static str,
    done: String,
    /// The machine runs afterwards, so its screen is shown.
    show: bool,
    outcome: Outcome,
}

/// Restore points of the machine whose page is open.
#[derive(Default)]
pub struct Points {
    key: String,
    list: PointList,
    /// Machines that forget their changes have none.
    possible: bool,
    asked: Asked,
    work: Option<Work>,
}

impl Points {
    /// Whether the machine, whose page is open, has none.
    pub fn is_empty_for(&self, key: &str) -> bool {
        self.key != key || self.list.points.is_empty()
    }
}

impl App {
    /// Look at the restore points of the machine that is selected.
    pub(crate) fn read_points(&mut self) {
        let Some(key) = self.selected.clone() else { return };
        if self.points.key != key {
            (self.points.key, self.points.asked) = (key.clone(), Asked::Nothing);
        }
        let read = match (linux::vm_name(&key), &self.vm_store) {
            (Some(vm), Some(store)) => store.list_points(vm).map(|list| (list, store.points_to_add(vm).is_ok())),
            _ => self.store.list_points(&key).map(|list| (list, self.store.points_to_add(&key).is_ok())).map_err(|e| e.to_string()),
        };
        (self.points.list, self.points.possible) = read.unwrap_or_else(|e| {
            tracing::warn!("restore points of `{key}`: {e}");
            Default::default()
        });
    }

    pub(crate) fn update_points(&mut self, message: PointMessage) {
        let points = &mut self.points;
        match message {
            PointMessage::New => {
                let taken = |name: &String| points.list.points.iter().any(|p| p.name == *name);
                let name = (points.list.points.len() + 1..).map(|n| format!("Restore point {n}")).find(|name| !taken(name));
                points.asked = Asked::Name(name.unwrap_or_default());
            }
            PointMessage::Name(name) => points.asked = Asked::Name(name),
            PointMessage::GoBack(id) => points.asked = Asked::GoBack(id),
            PointMessage::Remove(id) => points.asked = Asked::Remove(id),
            PointMessage::Cancel => points.asked = Asked::Nothing,
            PointMessage::Add => {
                if let Asked::Name(name) = std::mem::take(&mut points.asked) {
                    let done = format!("Restore point `{name}` is made.");
                    self.work_on_points("Making the restore point…", done, false, move |client, key| client.add_point(key, &name));
                }
            }
            PointMessage::Confirm => {
                let (Asked::GoBack(id) | Asked::Remove(id)) = points.asked else { return };
                let back = matches!(std::mem::take(&mut points.asked), Asked::GoBack(_));
                let Some(point) = points.list.points.iter().find(|p| p.id == id).cloned() else { return };
                if back {
                    let done = format!("Back at `{}`.", point.name);
                    self.work_on_points("Going back…", done, point.running, move |client, key| client.go_back(key, id));
                } else {
                    let done = format!("Restore point `{}` is removed.", point.name);
                    self.work_on_points("Removing the restore point…", done, false, move |client, key| client.remove_point(key, id));
                }
            }
        }
    }

    fn work_on_points(
        &mut self,
        doing: &'static str,
        done: String,
        show: bool,
        work: impl FnOnce(&LabClient, &str) -> Result<(), LabError> + Send + 'static,
    ) {
        if self.points.work.is_some() {
            return;
        }
        self.notice = None;
        let (key, outcome) = (self.points.key.clone(), Outcome::default());
        self.points.work = Some(Work { key: key.clone(), doing, done, show, outcome: outcome.clone() });
        let lab = self.lab.clone();
        std::thread::spawn(move || {
            let result = lab.client().and_then(|client| work(&client, &key));
            *outcome.lock().unwrap_or_else(|e| e.into_inner()) = Some(result);
        });
    }

    /// Notice what the service has done; called again and again.
    pub(crate) fn follow_points(&mut self) -> Task<Message> {
        let outcome = self.points.work.as_ref().and_then(|w| w.outcome.lock().unwrap_or_else(|e| e.into_inner()).take());
        let Some(result) = outcome else { return Task::none() };
        let Some(work) = self.points.work.take() else { return Task::none() };
        let ok = result.is_ok();
        self.notice = Some(match result {
            Ok(()) => work.done,
            Err(e) => e.to_string(),
        });
        self.reload();
        if ok && work.show { self.open_device_window(&work.key) } else { Task::none() }
    }

    /// `None` for machines that have no restore points.
    pub(crate) fn points_view(&self, key: &str) -> Option<Element<'_, Message>> {
        let Points { list, possible, asked, work, .. } = &self.points;
        if self.points.key != key || !(*possible || !list.points.is_empty()) {
            return None;
        }
        let status = self.status_of(key);
        // Not while it starts or stops.
        let steady = work.is_none() && (!status.is_live() || status == Status::Running);
        let new = button(text("New restore point").size(13)).style(look::plain_button);
        let title = row![text("Restore points").size(14).font(look::BOLD)].push(
            (!list.points.is_empty()).then(|| {
                text(format!("{} on this PC", util::gib(list.used_mib as usize))).size(12).style(look::grey)
            }),
        );
        let title = title
            .push(space::horizontal())
            .push(possible.then(|| new.on_press_maybe(steady.then_some(Message::Points(PointMessage::New)))));
        let mut page = column![title.spacing(12).align_y(Alignment::Center), look::thin()].spacing(8);

        if let Some(work) = work.as_ref().filter(|w| w.key == key) {
            page = page.push(text(work.doing).size(13).color(look::ORANGE_DARK));
        }
        if let Asked::Name(name) = asked {
            let field = text_input("Name", name).on_input(|name| Message::Points(PointMessage::Name(name)));
            let add = (steady && !name.trim().is_empty()).then_some(Message::Points(PointMessage::Add));
            let question = row![
                field.on_submit_maybe(add.clone()).size(13).width(Length::Fill),
                button(text("Cancel").size(13)).style(look::plain_button).on_press(Message::Points(PointMessage::Cancel)),
                button(text("Make it").size(13)).style(look::main_button).on_press_maybe(add),
            ];
            page = page.push(question.spacing(8).align_y(Alignment::Center));
        }
        if list.points.is_empty() && !matches!(asked, Asked::Name(_)) && work.is_none() {
            let about = "Keep the machine as it is now, to come back to it when something goes wrong.";
            page = page.push(text(about).size(13).style(look::grey));
        }
        for point in list.points.iter().rev() {
            let question = match asked {
                Asked::GoBack(id) if *id == point.id => {
                    let what = if point.running { "with the programs that were open" } else { "switched off" };
                    Some((format!("Go back to `{}`, {what}? Everything since the last restore point is lost.", point.name), "Go back"))
                }
                Asked::Remove(id) if *id == point.id => {
                    Some((format!("Remove `{}`? The machine stays as it is now.", point.name), "Remove it"))
                }
                _ => None,
            };
            // It takes the place of the buttons that were pressed, which is certainly visible.
            if let Some((question, yes)) = question {
                let confirm = steady.then_some(Message::Points(PointMessage::Confirm));
                // At the other end than the button that was pressed: the second click of a double
                // click must not be the answer.
                let question = row![
                    button(text(yes).size(13)).style(look::danger_button).on_press_maybe(confirm),
                    text(question).size(13).width(Length::Fill),
                    button(text("Cancel").size(13)).style(look::plain_button).on_press(Message::Points(PointMessage::Cancel)),
                ];
                page = page.push(container(question.spacing(8).align_y(Alignment::Center)).padding(10).style(look::alert));
            } else {
                page = page.push(self.point_view(point, list.current == Some(point.id), steady));
            }
        }
        Some(page.into())
    }

    fn point_view<'a>(&self, point: &'a Point, current: bool, steady: bool) -> Element<'a, Message> {
        let press = |label, message| {
            let message = steady.then_some(Message::Points(message));
            button(text(label).size(12)).padding([4, 10]).style(look::plain_button).on_press_maybe(message)
        };
        let state = if point.running { "running" } else { "off" };
        let mut about = format!("{}, {state}", point.age());
        if current {
            about.push_str(", the machine went on from here");
        }
        row![
            icon(Icon::Circle, 12.0, if current { look::ORANGE } else { look::SILVER }),
            text(&point.name).size(14),
            text(about).size(12).style(look::grey).width(Length::Fill),
            press("Restore", PointMessage::GoBack(point.id)),
            press("Remove", PointMessage::Remove(point.id)),
        ]
        .spacing(10)
        .align_y(Alignment::Center)
        .into()
    }
}
