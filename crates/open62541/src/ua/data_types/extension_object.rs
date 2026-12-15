use std::ffi::c_void;

use open62541_sys::{UA_ExtensionObjectEncoding, UA_ExtensionObject_setValueCopy};

use crate::{DataType, ua};

crate::data_type!(ExtensionObject);

impl ExtensionObject {
    /// Creates an extension object whose binary body is already encoded.
    ///
    /// `type_id` is the binary encoding node ID of the structured DataType.
    #[must_use]
    pub fn from_encoded(type_id: &ua::NodeId, body: &[u8]) -> Self {
        let mut value = Self::init();
        value.0.encoding = UA_ExtensionObjectEncoding::UA_EXTENSIONOBJECT_ENCODED_BYTESTRING;
        // SAFETY: `encoding` selects the `encoded` union variant; writing it initializes the
        // union storage with owned NodeId/ByteString values that `UA_clear()` will release.
        unsafe {
            let encoded = value.0.content.encoded.as_mut();
            // 深拷贝：该值归 ExtensionObject 所有，会在 UA_clear 时释放。
            encoded.typeId = crate::DataType::into_raw(type_id.clone());
            encoded.body = crate::DataType::into_raw(ua::ByteString::new(body));
        }
        value
    }

    /// Creates extension object from value.
    #[must_use]
    pub fn new<T: DataType>(value: &T) -> Self {
        let mut extension_object = Self::init();

        // We cannot call `UA_ExtensionObject_setValue()`. This would avoid the copy but it would
        // not work on stack-based values because deallocation always happens with `UA_free()`.
        unsafe {
            UA_ExtensionObject_setValueCopy(
                extension_object.as_mut_ptr(),
                // SAFETY: `UA_ExtensionObject_setValueCopy()` expects `*mut c_void` but does not
                // actually mutate the value, it only calls `UA_copy()` internally.
                value.as_ptr().cast::<c_void>().cast_mut(),
                T::data_type(),
            );
        }

        extension_object
    }

    /// Gets encoded type ID.
    #[must_use]
    pub fn encoded_type_id(&self) -> Option<&ua::NodeId> {
        if !matches!(
            self.0.encoding,
            UA_ExtensionObjectEncoding::UA_EXTENSIONOBJECT_ENCODED_NOBODY
                | UA_ExtensionObjectEncoding::UA_EXTENSIONOBJECT_ENCODED_BYTESTRING
                | UA_ExtensionObjectEncoding::UA_EXTENSIONOBJECT_ENCODED_XML
        ) {
            return None;
        }

        // SAFETY: Encoding indicates encoded object, union variant is valid.
        let encoded_content = unsafe { self.0.content.encoded.as_ref() };

        Some(ua::NodeId::raw_ref(&encoded_content.typeId))
    }

    /// Gets encoded byte string content.
    #[must_use]
    pub fn encoded_content_bytestring(&self) -> Option<(&ua::NodeId, &ua::ByteString)> {
        if !matches!(
            self.0.encoding,
            UA_ExtensionObjectEncoding::UA_EXTENSIONOBJECT_ENCODED_BYTESTRING
        ) {
            return None;
        }

        // SAFETY: Encoding indicates encoded object, union variant is valid.
        let encoded_content = unsafe { self.0.content.encoded.as_ref() };

        Some((
            ua::NodeId::raw_ref(&encoded_content.typeId),
            ua::ByteString::raw_ref(&encoded_content.body),
        ))
    }

    /// Gets encoded XML content.
    #[must_use]
    pub fn encoded_content_xml(&self) -> Option<(&ua::NodeId, &ua::String)> {
        if !matches!(
            self.0.encoding,
            UA_ExtensionObjectEncoding::UA_EXTENSIONOBJECT_ENCODED_XML
        ) {
            return None;
        }

        // SAFETY: Encoding indicates encoded object, union variant is valid.
        let encoded_content = unsafe { self.0.content.encoded.as_ref() };

        Some((
            ua::NodeId::raw_ref(&encoded_content.typeId),
            ua::String::raw_ref(&encoded_content.body),
        ))
    }

    /// Gets decoded content.
    #[must_use]
    pub fn decoded_content<T: DataType>(&self) -> Option<&T> {
        if !matches!(
            self.0.encoding,
            UA_ExtensionObjectEncoding::UA_EXTENSIONOBJECT_DECODED
                | UA_ExtensionObjectEncoding::UA_EXTENSIONOBJECT_DECODED_NODELETE
        ) {
            return None;
        }

        let decoded_content = unsafe { self.0.content.decoded.as_ref() };

        // This matches the implementation of `UA_ExtensionObject_hasDecodedType()`.
        if decoded_content.data.is_null() || decoded_content.type_ != T::data_type() {
            return None;
        }

        // SAFETY: Pointer is valid and points to decoded data of the expected type.
        unsafe { decoded_content.data.cast::<T::Inner>().as_ref() }.map(T::raw_ref)
    }
}
