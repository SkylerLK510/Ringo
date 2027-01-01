//! One set of rules for text that is kept, shown or given to an agent: what may hold a credential, and what is left of
//! terminal output without its escape codes.
//!
//! The rules go by names and shapes. They can miss a secret and they hide some harmless text, so what they let through
//! is still private. Nothing here reads the environment: the caller gives the home folder.
//!
//! Not here, on purpose: which variables an agent's process is started without (`withheld` in `ringo-cli`, and the
//! `scrubbed` of its pipelines). Those keep a turn on the owner's subscription, and hiding text is another question.
pub mod escapes;
pub mod places;
pub mod secrets;
