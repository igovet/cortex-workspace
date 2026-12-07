//! The shell's unbound UI-thread models. Later screens can bind them directly.
use slint::{Model, VecModel};
use std::{
    cell::RefCell,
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

thread_local! {
    static MODELS: RefCell<Option<WindowModels>> = const { RefCell::new(None) };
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
        MODELS.with_borrow_mut(|slot| {
            if let Some(models) = slot {
                models.accept(Event::State(StartupState::Unavailable));
            }
        });
    }

    pub fn dispatch(&self) -> impl Fn(Event) + Send + 'static {
        let alive: Weak<()> = Arc::downgrade(&self.0);
        move |event| {
            let alive = alive.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if alive.upgrade().is_some() {
                    MODELS.with_borrow_mut(|slot| {
                        if let Some(models) = slot {
                            models.accept(event);
                        }
                    });
                }
            });
        }
    }
}

impl Drop for WindowSession {
    fn drop(&mut self) {
        MODELS.with(|slot| slot.replace(None));
    }
}
