use thiserror::Error;

#[derive(Debug, Error)]
pub enum PointError {
    #[error("点位不存在: {0}")]
    NotFound(String),

    #[error("点位已经存在: {0}")]
    AlreadyExists(String),

    #[error("点位映射冲突: {0}")]
    MappingConflict(String),

    #[error("点位类型不匹配: {0}")]
    TypeMismatch(String),

    #[error("无效的点位值: {0}")]
    InvalidValue(String),

    #[error("点位存储锁异常")]
    LockPoisoned,

    #[error("点位禁止外部写入: {0}")]
    NotWritable(String),

    #[error("点位值超出允许范围: {id}, value={value}")]
    OutOfRange { id: String, value: f64 },
}
