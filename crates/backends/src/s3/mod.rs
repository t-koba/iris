pub mod adapter;
pub mod capabilities;
#[cfg(any(test, feature = "s3-test-support"))]
#[doc(hidden)]
pub mod test_support;
