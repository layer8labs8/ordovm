//! Says what this computer still needs before it can run machines, and turns it on.

use iced::widget::{button, column, container, text};
use iced::{Element, Length, Task};
use ordovm_hv::Readiness;

use crate::look;

/// What is known about this computer, and an attempt to change it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ready {
    pub state: Readiness,
    /// Windows is turning on its part; the user may have to allow it.
    pub working: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub enum ReadyMessage {
    TurnOn,
    TurnedOn(Result<(), String>),
}

impl Ready {
    pub fn check() -> Self {
        Self { state: ordovm_hv::readiness(), working: false, error: None }
    }

    pub fn update(&mut self, message: ReadyMessage) -> Task<ReadyMessage> {
        match message {
            ReadyMessage::TurnOn => {
                (self.working, self.error) = (true, None);
                in_background(turn_on, ReadyMessage::TurnedOn)
            }
            ReadyMessage::TurnedOn(result) => {
                self.working = false;
                match result {
                    Ok(()) => self.state = Readiness::NotRunning,
                    Err(e) => self.error = Some(e),
                }
                Task::none()
            }
        }
    }

    /// `None` if nothing is missing.
    pub fn view(&self) -> Option<Element<'_, ReadyMessage>> {
        let (title, help) = match self.state {
            Readiness::Ready => return None,
            Readiness::NoVirtualization => (
                "Virtualization is off on this computer",
                "Turn on \"Intel Virtualization Technology\" or \"SVM\" in the BIOS settings of the computer. \
                 Machines cannot run without it.",
            ),
            Readiness::NotRunning => (
                "Restart the computer",
                "Windows finishes turning on virtual machines when the computer starts again.",
            ),
            Readiness::Off if cfg!(windows) => (
                "Windows must turn on virtual machines",
                "OrdoVM uses \"Windows Hypervisor Platform\", a part of Windows that is off. \
                 Windows asks you to allow it, and the computer has to be restarted afterwards.",
            ),
            Readiness::Off => ("Virtual machines are off", "OrdoVM needs /dev/kvm and the right to use it."),
        };
        let mut content = column![text(title).font(look::BOLD), text(help).size(13)].spacing(8);
        if let Some(e) = &self.error {
            content = content.push(text(e).size(13).color(look::RED));
        }
        if cfg!(windows) && self.state == Readiness::Off {
            let label = if self.working { "Turning it on…" } else { "Turn it on" };
            let press = (!self.working).then_some(ReadyMessage::TurnOn);
            content = content.push(button(text(label)).padding([6, 16]).style(look::black_button).on_press_maybe(press));
        }
        Some(container(content).padding(14).width(Length::Fill).style(look::alert).into())
    }
}

fn turn_on() -> Result<(), String> {
    #[cfg(windows)]
    {
        ordovm_setup::system::turn_on_hypervisor_platform()
    }
    #[cfg(not(windows))]
    {
        Err("Only Windows can do this by itself.".into())
    }
}

/// Run `work` on a thread of its own, so that the window goes on.
pub fn in_background<T: Send + 'static, M: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
    message: impl Fn(T) -> M + Send + 'static,
) -> Task<M> {
    let (sender, receiver) = iced::futures::channel::oneshot::channel();
    std::thread::spawn(move || drop(sender.send(work())));
    Task::future(receiver).then(move |result| match result {
        Ok(value) => Task::done(message(value)),
        // The thread has ended without an answer.
        Err(_) => Task::none(),
    })
}
