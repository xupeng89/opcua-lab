use crate::ua;

crate::data_type!(EnumDefinition);

impl EnumDefinition {
    /// Creates an enumeration definition from fields.
    ///
    /// Field order is the order of the `EnumStrings` / definition indexes.
    #[must_use]
    pub fn new(fields: ua::Array<ua::EnumField>) -> Self {
        let (fields_size, fields) = fields.into_raw_parts();
        // SAFETY: `UA_EnumDefinition` owns the array; ownership moves into the wrapper which
        // releases it again with `UA_clear()` on drop.
        unsafe {
            <Self as crate::DataType>::from_raw(open62541_sys::UA_EnumDefinition {
                fieldsSize: fields_size,
                fields,
            })
        }
    }

    #[must_use]
    pub fn fields(&self) -> Option<ua::Array<ua::EnumField>> {
        // TODO: Adjust signature to return non-owned value instead.
        ua::Array::from_raw_parts(self.0.fieldsSize, self.0.fields)
    }
}
