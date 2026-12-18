//! `media::DecoderStatus` collapsed to the three outcomes a pull decoder needs.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReceiveResult {
    /// The output argument was filled.
    Frame,
    /// Feed another `DecoderBuffer`.
    NeedInput,
    /// Stream fully drained (after `flush()`).
    Eof,
    Error,
}
