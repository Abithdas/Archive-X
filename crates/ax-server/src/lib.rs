//! Archive X front door (library part, so the tests can start the server in-process).
pub mod auth;
pub mod config;
pub mod desktop_guard;
pub mod guard;
pub mod learning;
pub mod names;
pub mod native;
mod native_ai;
mod native_library;
mod native_media;
mod native_photos;
mod native_play;
mod native_stream;
pub mod optimize;
pub mod proxy;
pub mod server;
pub mod static_files;
pub mod tool;
