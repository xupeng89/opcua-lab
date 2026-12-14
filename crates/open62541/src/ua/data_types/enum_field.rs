use crate::{DataType as _, ua};

crate::data_type!(EnumField);

impl EnumField {
    /// Creates an enumeration field.
    ///
    /// # Errors
    ///
    /// The strings must not contain any NUL bytes.
    pub fn new(
        name: &str,
        value: i32,
        display_name: &str,
        description: &str,
    ) -> crate::Result<Self> {
        let name = ua::String::new(name)?;
        let display_name = ua::LocalizedText::new("zh-CN", display_name)?;
        let description = ua::LocalizedText::new("zh-CN", description)?;
        // SAFETY: `UA_EnumField` owns its string fields; ownership moves into the wrapper which
        // releases them again with `UA_clear()` on drop.
        Ok(unsafe {
            <Self as crate::DataType>::from_raw(open62541_sys::UA_EnumField {
                value: i64::from(value),
                displayName: crate::DataType::into_raw(display_name),
                description: crate::DataType::into_raw(description),
                name: crate::DataType::into_raw(name),
            })
        })
    }

    #[must_use]
    pub fn description(&self) -> &ua::LocalizedText {
        ua::LocalizedText::raw_ref(&self.0.description)
    }

    #[must_use]
    pub fn display_name(&self) -> &ua::LocalizedText {
        ua::LocalizedText::raw_ref(&self.0.displayName)
    }

    #[must_use]
    pub fn name(&self) -> &ua::String {
        ua::String::raw_ref(&self.0.name)
    }

    #[must_use]
    pub const fn value(&self) -> i64 {
        self.0.value
    }
}
