//! Macros for generated message types.

/// Declares the message types that `r2kernel_build::messages` generated from
/// the spec files of this package in `build.rs`.
///
/// It adds the modules `msg` and, for contracts with messages of their own,
/// `api` where it is called:
///
/// ```ignore
/// r2kernel::include_messages!();
///
/// use msg::acme::gripper::v1::GripperState;
/// ```
#[macro_export]
macro_rules! include_messages {
    () => {
        ::core::include!(::core::concat!(::core::env!("OUT_DIR"), "/r2kernel_messages.rs"));
    };
}

/// Implements [`Message`](crate::message::Message) for a generated struct. The
/// fields must be in the order of the dictionary: a node has no name.
#[doc(hidden)]
#[macro_export]
macro_rules! __message {
    ($name:ident, $reference:literal, $fingerprint:literal, [$($field:ident),*]) => {
        impl $crate::message::Message for $name {
            const REF: &'static str = $reference;
            const FINGERPRINT: &'static str = $fingerprint;
            const FIELDS: ::core::primitive::usize = <[&str]>::len(&[$(::core::stringify!($field)),*]);

            #[allow(unused_mut)]
            fn write_fields<'a>(&'a self, nodes: &mut $crate::message::NodeWriter<'a>, at: ::core::primitive::usize) {
                let mut next = at;
                $(
                    $crate::message::Field::write(&self.$field, nodes, next);
                    next += 1;
                )*
                let _ = (nodes, next);
            }

            #[allow(unused_mut)]
            fn read_fields(
                nodes: &$crate::message::NodeReader<'_>,
                at: ::core::primitive::usize,
            ) -> ::core::result::Result<Self, $crate::message::DecodeError> {
                let mut next = at;
                let message = Self {
                    $($field: {
                        let value = $crate::message::Field::read(nodes, next)?;
                        next += 1;
                        value
                    },)*
                };
                let _ = (nodes, next);
                ::core::result::Result::Ok(message)
            }

            fn text_field(&self, name: &str) -> ::core::option::Option<&str> {
                match name {
                    $(::core::stringify!($field) => $crate::message::Field::as_text(&self.$field),)*
                    _ => ::core::option::Option::None,
                }
            }
        }
    };
}
