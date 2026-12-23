// TTP - Talk To Paste
// Transcription module - Groq Whisper + AI polish

pub(crate) mod cleanup;
pub(crate) mod convert;
pub(crate) mod pipeline;
pub mod polish; // public for tests/polish_golden.rs; see lib.rs
pub(crate) mod whisper;
pub(crate) mod backup;
pub(crate) mod pending;
pub(crate) mod refused;

pub(crate) use pipeline::process_recording;
pub(crate) use whisper::transcribe_audio;
