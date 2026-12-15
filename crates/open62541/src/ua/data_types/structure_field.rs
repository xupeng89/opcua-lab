use crate::{DataType, ua};

crate::data_type!(StructureField);

impl StructureField {
    /// Creates a scalar structure field.
    ///
    /// # Errors
    ///
    /// The strings must not contain any NUL bytes.
    pub fn new(name: &str, data_type: &ua::NodeId, description: &str) -> crate::Result<Self> {
        let name = ua::String::new(name)?;
        let description = ua::LocalizedText::new("zh-CN", description)?;
        // SAFETY: `UA_StructureField` owns its name/description/dataType; ownership moves into the
        // wrapper which releases it again with `UA_clear()` on drop.
        Ok(unsafe {
            <Self as crate::DataType>::from_raw(open62541_sys::UA_StructureField {
                name: crate::DataType::into_raw(name),
                description: crate::DataType::into_raw(description),
                dataType: crate::DataType::into_raw(data_type.clone()),
                valueRank: -1,
                arrayDimensionsSize: 0,
                arrayDimensions: std::ptr::null_mut(),
                maxStringLength: 0,
                isOptional: false,
            })
        })
    }

    #[must_use]
    pub fn name(&self) -> &ua::String {
        ua::String::raw_ref(&self.0.name)
    }

    #[must_use]
    pub fn description(&self) -> &ua::LocalizedText {
        ua::LocalizedText::raw_ref(&self.0.description)
    }

    #[must_use]
    pub fn data_type(&self) -> &ua::NodeId {
        ua::NodeId::raw_ref(&self.0.dataType)
    }

    #[must_use]
    pub const fn value_rank(&self) -> i32 {
        self.0.valueRank
    }

    #[must_use]
    pub fn array_dimensions(&self) -> Option<Vec<u32>> {
        // TODO: Adjust signature to return non-owned value instead.
        ua::Array::<ua::UInt32>::from_raw_parts(self.0.arrayDimensionsSize, self.0.arrayDimensions)
            .map(|array_dimensions| array_dimensions.iter().map(ua::UInt32::value).collect())
    }

    #[must_use]
    pub const fn max_string_length(&self) -> u32 {
        self.0.maxStringLength
    }

    #[must_use]
    pub const fn is_optional(&self) -> bool {
        self.0.isOptional
    }
}
