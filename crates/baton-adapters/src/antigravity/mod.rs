mod adapter;
mod desktop_adapter;
mod ide_adapter;
mod parser;
mod summary;
#[cfg(test)]
mod tests;
mod writer;

pub use self::adapter::AntigravityAdapter;
pub use self::desktop_adapter::AntigravityDesktopAdapter;
pub use self::ide_adapter::AntigravityIdeAdapter;
