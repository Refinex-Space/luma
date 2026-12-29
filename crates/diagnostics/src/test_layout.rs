use gpui::{
    AnyElement, App, Bounds, Element, ElementId, Global, GlobalElementId, InspectorElementId,
    LayoutId, Pixels, VisualTestContext, Window, WindowId,
};
use std::{cell::Cell, panic::Location};

struct Measurement {
    window: WindowId,
    name: &'static str,
    bounds: Cell<Option<Bounds<Pixels>>>,
}

impl Global for Measurement {}

pub(super) fn bounds(cx: &mut VisualTestContext, name: &'static str) -> Bounds<Pixels> {
    cx.update(|window, cx| {
        cx.set_global(Measurement {
            window: window.window_handle().window_id(),
            name,
            bounds: Cell::default(),
        });
        window.refresh();
    });
    cx.run_until_parked();
    cx.update(|_, cx| cx.remove_global::<Measurement>().bounds.get())
        .unwrap_or_else(|| panic!("{name} was not painted"))
}

// GPUI strips debug selectors in optimized dependencies. Reuse the child's
// layout node so measuring a hit target never changes its flex constraints.
pub(super) struct Probe {
    pub name: &'static str,
    pub child: AnyElement,
}

impl Element for Probe {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        (self.child.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.child.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.child.paint(window, cx);
        if let Some(probe) = cx.try_global::<Measurement>()
            && probe.name == self.name
            && probe.window == window.window_handle().window_id()
        {
            probe.bounds.set(Some(bounds));
        }
    }
}
