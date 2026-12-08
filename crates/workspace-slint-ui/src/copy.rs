//! Result-bearing copy adapter shared by native overlay hosts.

/// An adapter used by the UI thread. A successful result must mean the
/// platform accepted the write; a silent/void API is not evidence of success.
pub trait Clipboard {
    type Error;

    fn write_text(&mut self, text: &str) -> Result<(), Self::Error>;
}

impl<F, E> Clipboard for F
where
    F: FnMut(&str) -> Result<(), E>,
{
    type Error = E;

    fn write_text(&mut self, text: &str) -> Result<(), E> {
        self(text)
    }
}

/// Convert the host clipboard result to KitCopyId's callback. Never issue an
/// empty write; an uninstalled adapter should leave the Slint callback false.
pub fn copy_id(clipboard: &mut impl Clipboard, id: &str) -> bool {
    !id.is_empty() && clipboard.write_text(id).is_ok()
}
