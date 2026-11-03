use open62541::ua;
use std::collections::HashMap;
#[derive(Clone)]
pub struct Entry {
    pub name: String,
    pub depth: usize,
    pub node_id: ua::NodeId,
    pub data_type: String,
    pub writable: bool,
}

pub struct App {
    pub connected: bool,
    pub status: String,
    pub entries: Vec<Entry>,
    pub values: HashMap<String, String>,
    pub selected: usize,
    pub input: Option<String>,
    pub logs: Vec<String>,
    pub quit: bool,
}
impl App {
    pub fn new() -> Self {
        Self {
            connected: false,
            status: "Connecting".into(),
            entries: vec![],
            values: HashMap::new(),
            selected: 0,
            input: None,
            logs: vec![],
            quit: false,
        }
    }
    pub fn log(&mut self, text: impl Into<String>) {
        self.logs.push(text.into());
        if self.logs.len() > 120 {
            self.logs.remove(0);
        }
    }
    pub fn selected_entry(&self) -> Option<&Entry> {
        self.entries.get(self.selected)
    }
}

impl Default for App {
    fn default() -> Self {
        Self::new()
    }
}
