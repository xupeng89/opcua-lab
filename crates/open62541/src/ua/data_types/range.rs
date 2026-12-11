crate::data_type!(Range);

impl Range {
    /// 用上下限构造，供 `EURange` / `InstrumentRange` 等标准属性使用。
    #[must_use]
    pub fn new(low: f64, high: f64) -> Self {
        // SAFETY: `UA_Range` 只含两个标量字段，不存在需要交接的所有权，直接按值交给包装类型接管。
        unsafe { <Self as crate::DataType>::from_raw(open62541_sys::UA_Range { low, high }) }
    }

    #[must_use]
    pub const fn low(&self) -> f64 {
        self.0.low
    }

    #[must_use]
    pub const fn high(&self) -> f64 {
        self.0.high
    }
}
