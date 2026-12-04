pub mod ansi;
pub mod buffer;
pub mod graphics_task;
pub mod headless;
pub mod message_filter;
pub mod palette;
pub mod screen;
pub mod selection;
pub mod special_char;
pub mod test_panel;
pub mod theme;

pub trait Serialize {
    fn serialize(&self) -> String;
}
