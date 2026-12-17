use crate::{FilterOperand, ua};

crate::data_type!(ElementOperand);

impl ElementOperand {
    /// Sets the zero-based index of the referenced ContentFilter element.
    #[must_use]
    pub fn with_index(mut self, index: u32) -> Self {
        self.0.index = index;
        self
    }
}

impl FilterOperand for ElementOperand {
    fn to_extension_object(&self) -> ua::ExtensionObject {
        ua::ExtensionObject::new(self)
    }
}
