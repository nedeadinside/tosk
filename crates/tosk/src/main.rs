#![allow(dead_code)]

mod app;
mod client;
mod daemon;
mod event;
mod feed;
mod files;
mod keys;
mod markdown;
mod popup;
mod tab;
#[cfg(test)]
mod testing;

#[tokio::main]
async fn main() {}
