// True Observer: classic Subject/Observer with Rc<RefCell> listeners,
// add_observer registers, broadcast iterates and notifies all.

use std::cell::RefCell;
use std::rc::Rc;

pub trait Listener {
    fn changed(&self, state: i32);
}

pub struct Subject {
    // (1) collection of trait-objects
    listeners: Vec<Rc<RefCell<dyn Listener>>>,
    state: i32,
}

impl Subject {
    pub fn new() -> Self {
        Subject {
            listeners: Vec::new(),
            state: 0,
        }
    }

    // (2) register method
    pub fn add_observer(&mut self, listener: Rc<RefCell<dyn Listener>>) {
        self.listeners.push(listener);
    }

    pub fn set_state(&mut self, state: i32) {
        self.state = state;
        self.broadcast();
    }

    // (3) notify method that iterates
    pub fn broadcast(&self) {
        for listener in &self.listeners {
            listener.borrow().changed(self.state);
        }
    }
}
