use std::cell::RefCell;
use tokio::sync::mpsc::Sender;
thread_local! { static SENDER: RefCell<Option<Sender<String>>> = const { RefCell::new(None) }; }
pub(crate) fn install(sender: Sender<String>) {
    SENDER.with(|slot| *slot.borrow_mut() = Some(sender));
}
pub(crate) fn clear() {
    SENDER.with(|slot| *slot.borrow_mut() = None);
}
pub(crate) fn active() -> bool {
    SENDER.with(|slot| slot.borrow().is_some())
}
pub(crate) fn emit(text: &str) {
    SENDER.with(|slot| {
        if let Some(sender) = slot.borrow().as_ref() {
            let _ = sender.try_send(text.to_owned());
        }
    });
}
