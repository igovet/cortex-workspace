//! The shell's unbound UI-thread models. Later screens can bind them directly.
use slint::{Model, VecModel};
use std::{
    cell::RefCell,
    rc::Rc,
    sync::{Arc, Weak},
};
use workspace_client_core::{
    bootstrap::{Event, StartupState},
    diff::{ChangeSet, RowOp},
    model::{Machine, Project},
};

/// Apply sequential core indices directly, preserving the allocation on moves.
pub fn apply<K, T: 'static>(model: &VecModel<Arc<T>>, changes: &ChangeSet<K, T>) {
    for change in changes.operations() {
        match change {
            RowOp::Insert { index, row, .. } => model.insert(*index, row.clone()),
            RowOp::Remove { index, .. } => {
                model.remove(*index);
            }
            RowOp::Update { index, row, .. } => model.set_row_data(*index, row.clone()),
            RowOp::Move { from, to, .. } => model.insert(*to, model.remove(*from)),
        }
    }
}

#[derive(Default)]
pub struct WindowModels {
    pub machines: VecModel<Arc<Machine>>,
    pub projects: VecModel<Arc<Project>>,
    pub state: Option<StartupState>,
}

impl WindowModels {
    /// The machine as the shell shows it: its name and kind, connection, project count.
    pub fn machine_view(&self) -> crate::shell::view::MachineView {
        let mut view = crate::shell::view::MachineView {
            state: self.state.clone(),
            projects: self.projects.row_count(),
            ..Default::default()
        };
        if let Some(machine) = self.machines.row_data(0) {
            view.name = machine.name.clone();
            view.kind = machine.kind;
        }
        view
    }

    pub fn accept(&mut self, event: Event) {
        match event {
            Event::Machines(changes) => apply(&self.machines, &changes),
            Event::Projects(changes) => apply(&self.projects, &changes),
            Event::State(state) => self.state = Some(state),
            // No board, execution or address widget is bound in the current shell.
            _ => {}
        }
    }
}

type Listener = Rc<dyn Fn(&WindowModels)>;
type EventListener = Rc<dyn Fn(&Event)>;

thread_local! {
    static MODELS: RefCell<Option<WindowModels>> = const { RefCell::new(None) };
    static LISTENER: RefCell<Option<Listener>> = const { RefCell::new(None) };
    static EVENTS: RefCell<Option<EventListener>> = const { RefCell::new(None) };
}

/// Applies `event` on the UI thread, then tells the listeners (the shell) what changed.
fn accept(event: Event) {
    if MODELS.with_borrow(Option::is_none) {
        return;
    }
    let events = EVENTS.with_borrow(Clone::clone);
    if let Some(events) = events {
        events(&event);
    }
    let applied = MODELS.with_borrow_mut(|slot| {
        slot.as_mut().map(|models| {
            models.accept(event);
        })
    });
    if applied.is_none() {
        return;
    }
    let listener = LISTENER.with_borrow(Clone::clone);
    if let Some(listener) = listener {
        MODELS.with_borrow(|slot| {
            if let Some(models) = slot {
                listener(models);
            }
        });
    }
}

/// Models are created and dropped on the Slint thread, never moved into the
/// background dispatcher. A queued callback from a closed window is discarded.
pub struct WindowSession(Arc<()>);

impl WindowSession {
    pub fn new() -> Self {
        MODELS.with(|slot| slot.replace(Some(WindowModels::default())));
        Self(Arc::new(()))
    }

    pub fn unavailable(&self) {
        accept(Event::State(StartupState::Unavailable));
    }

    /// Called on the UI thread after every applied event, with the models as they are now.
    pub fn on_change(&self, listener: impl Fn(&WindowModels) + 'static) {
        LISTENER.with(|slot| slot.replace(Some(Rc::new(listener))));
    }

    /// Called on the UI thread with every event, in order, before the models apply it
    /// (the shell's client index follows the same changes).
    pub fn on_event(&self, listener: impl Fn(&Event) + 'static) {
        EVENTS.with(|slot| slot.replace(Some(Rc::new(listener))));
    }

    pub fn dispatch(&self) -> impl Fn(Event) + Send + 'static {
        let alive: Weak<()> = Arc::downgrade(&self.0);
        move |event| {
            let alive = alive.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if alive.upgrade().is_some() {
                    accept(event);
                }
            });
        }
    }
}

impl Drop for WindowSession {
    fn drop(&mut self) {
        LISTENER.with(|slot| slot.replace(None));
        EVENTS.with(|slot| slot.replace(None));
        MODELS.with(|slot| slot.replace(None));
    }
}
