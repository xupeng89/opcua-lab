//! Engineering units information.
//!
//! See also: <https://reference.opcfoundation.org/Core/Part8/v104/docs/5.6.3>

use crate::{DataType as _, ua};

crate::data_type!(EUInformation);

impl EUInformation {
    /// Creates engineering units information.
    ///
    /// Used for the standard `EngineeringUnits` property of variables. An empty
    /// `namespace_uri` means `unit_id` does not refer to UNECE CEFACT codes.
    ///
    /// # Errors
    ///
    /// The strings must not contain any NUL bytes.
    pub fn new(
        namespace_uri: &str,
        unit_id: i32,
        display_name: &str,
        description: &str,
    ) -> crate::Result<Self> {
        let namespace_uri = ua::String::new(namespace_uri)?;
        let display_name = ua::LocalizedText::new("", display_name)?;
        let description = ua::LocalizedText::new("", description)?;
        // SAFETY: `UA_EUInformation` owns its string fields; ownership moves into the wrapper
        // which releases them again with `UA_clear()` on drop.
        Ok(unsafe {
            <Self as crate::DataType>::from_raw(open62541_sys::UA_EUInformation {
                namespaceUri: crate::DataType::into_raw(namespace_uri),
                unitId: unit_id,
                displayName: crate::DataType::into_raw(display_name),
                description: crate::DataType::into_raw(description),
            })
        })
    }

    #[must_use]
    pub fn namespace_uri(&self) -> &ua::String {
        ua::String::raw_ref(&self.0.namespaceUri)
    }

    #[must_use]
    pub const fn unit_id(&self) -> ua::UnitId {
        ua::UnitId::new(self.0.unitId)
    }

    #[must_use]
    pub fn display_name(&self) -> &ua::LocalizedText {
        ua::LocalizedText::raw_ref(&self.0.displayName)
    }

    #[must_use]
    pub fn description(&self) -> &ua::LocalizedText {
        ua::LocalizedText::raw_ref(&self.0.description)
    }
}
