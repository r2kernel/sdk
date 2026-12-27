//! What a subsystem is allowed to do. The role is a type, so a call that the
//! role does not have is refused by the compiler.
//!
//! Control belongs to the part of a robot that runs in cycles: Components call
//! and serve it, Apps and Compounds do not have it. A Gateway stands in front
//! of a device and only serves Control. All other roles have Events, Procedures
//! and Operations.
//!
//! ```
//! # use r2kernel::{msg::core::common::primitive::v1::Empty, role, Context, Result, Timing};
//! fn stop(ctx: &Context<role::Component>, timing: Timing) -> Result<Empty> {
//!     ctx.transact_bound_control("motor", "stop", &Empty {}, timing)
//! }
//! ```
//!
//! An App has no such method:
//!
//! ```compile_fail,E0599
//! # use r2kernel::{msg::core::common::primitive::v1::Empty, role, Context, Result, Timing};
//! fn stop(ctx: &Context<role::App>, timing: Timing) -> Result<Empty> {
//!     ctx.transact_bound_control("motor", "stop", &Empty {}, timing)
//! }
//! ```

mod sealed {
    pub trait Sealed {}
}

/// The role of a subsystem, as `subsystem.role` of its manifest names it.
pub trait Role: sealed::Sealed + Send + Sync + 'static {
    /// The word in the manifest, such as `gateway`.
    const NAME: &'static str;
}

/// A role that uses Events, Procedures and Operations.
pub trait Communicates: Role {}

/// A role that calls Control endpoints.
pub trait CallsControl: Role {}

/// A role that provides Control endpoints.
pub trait ServesControl: Role {}

macro_rules! roles {
    ($($(#[$text:meta])* $role:ident = $name:literal;)*) => {$(
        $(#[$text])*
        #[derive(Debug, Clone, Copy)]
        pub enum $role {}
        impl sealed::Sealed for $role {}
        impl Role for $role {
            const NAME: &'static str = $name;
        }
    )*};
}

roles! {
    /// Uses a robot through its Compounds.
    App = "app";
    /// One function of a robot, such as odometry or a motion planner.
    Component = "component";
    /// The only owner of one device.
    Gateway = "gateway";
    /// Combines Components into the abilities that Apps use.
    Compound = "compound";
}

impl Communicates for App {}
impl Communicates for Component {}
impl Communicates for Compound {}
impl CallsControl for Component {}
impl ServesControl for Component {}
impl ServesControl for Gateway {}

/// Compiles every kind of call with every role. A call that the role does not
/// have must be refused by the compiler.
#[cfg(doctest)]
mod calls {
    macro_rules! calls { ($($name:ident: $role:literal $result:literal $($call:literal)+;)*) => {$(
        #[doc = concat!(
            "```", $result, "\n",
            "use r2kernel::{msg::core::common::primitive::v1::Empty, role, CallOptions, Context, Result, Timing};\n",
            "fn call(ctx: &Context<role::", $role, ">, options: CallOptions, timing: Timing) -> Result<()> {\n",
            $("    ctx.", $call, "?;\n",)+
            "    Ok(())\n}\n```")]
        struct $name;
    )*} }

    calls! {
        Component: "Component" "" "publish_event(\"x\", &Empty {})" "call_bound_procedure::<_, Empty>(\"b\", \"x\", &Empty {}, options)"
            "start_bound_operation(\"b\", \"x\", &Empty {}, options)" "transact_bound_control::<_, Empty>(\"b\", \"x\", &Empty {}, timing)"
            "register_control_endpoint(\"x\", |_, request: Empty| Ok(request))";
        App: "App" "" "publish_event(\"x\", &Empty {})" "call_bound_procedure::<_, Empty>(\"b\", \"x\", &Empty {}, options)"
            "start_bound_operation(\"b\", \"x\", &Empty {}, options)";
        Compound: "Compound" "" "publish_event(\"x\", &Empty {})" "call_bound_procedure::<_, Empty>(\"b\", \"x\", &Empty {}, options)"
            "start_bound_operation(\"b\", \"x\", &Empty {}, options)";
        Gateway: "Gateway" "" "register_control_endpoint(\"x\", |_, request: Empty| Ok(request))";

        AppCallsControl: "App" "compile_fail,E0599" "transact_bound_control::<_, Empty>(\"b\", \"x\", &Empty {}, timing)";
        AppServesControl: "App" "compile_fail,E0599" "register_control_endpoint(\"x\", |_, request: Empty| Ok(request))";
        CompoundCallsControl: "Compound" "compile_fail,E0599" "transact_bound_control::<_, Empty>(\"b\", \"x\", &Empty {}, timing)";
        CompoundServesControl: "Compound" "compile_fail,E0599" "register_control_endpoint(\"x\", |_, request: Empty| Ok(request))";
        GatewayCallsControl: "Gateway" "compile_fail,E0599" "transact_bound_control::<_, Empty>(\"b\", \"x\", &Empty {}, timing)";
        GatewayPublishes: "Gateway" "compile_fail,E0599" "publish_event(\"x\", &Empty {})";
        GatewayCallsProcedure: "Gateway" "compile_fail,E0599" "call_bound_procedure::<_, Empty>(\"b\", \"x\", &Empty {}, options)";
        GatewayStartsOperation: "Gateway" "compile_fail,E0599" "start_bound_operation(\"b\", \"x\", &Empty {}, options)";
    }
}
