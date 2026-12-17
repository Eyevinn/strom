//! Name the element that first returned a fatal flow error.
//!
//! A queue that sees its downstream refuse a buffer stops its task and posts
//! "Internal data stream error", naming itself. An element further down that
//! returned the error from its chain function posts nothing, so the log never
//! says which element it was (#1413). Every pad remembers the result of its
//! last push, so on an error the bus handler can walk downstream from the
//! element that posted it and find the deepest pad that holds a fatal result.
//!
//! This runs on the bus thread, once per error message, and reads pad state
//! only. It adds no probe and keeps no reference past the call.

use gstreamer as gst;
use gstreamer::prelude::*;
use std::collections::HashSet;

/// How many elements deep the walk goes. A real pipeline is far shallower; the
/// cap keeps a pathological graph from holding the bus thread.
const MAX_DEPTH: usize = 64;

/// The element that returned a fatal flow error, and what it returned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FirstFlowError {
    /// The element's path in the pipeline, parent names joined with `/`.
    pub element_path: String,
    /// The element's own name.
    pub element_name: String,
    /// The src pad that pushed into the element and got the error back.
    pub pad_name: String,
    /// The flow return.
    pub flow: gst::FlowError,
}

/// Walk downstream from `source`, the object that posted a bus error, and
/// return the deepest element whose upstream pad holds a fatal flow result.
/// `None` when no pad below `source` holds one: the posting element failed on
/// its own.
pub fn identify_first_flow_error(source: &gst::Object) -> Option<FirstFlowError> {
    let element = if let Some(element) = source.downcast_ref::<gst::Element>() {
        element.clone()
    } else {
        source.downcast_ref::<gst::Pad>()?.parent_element()?
    };
    let mut visited = HashSet::new();
    descend(&element, &mut visited, 0)
}

/// Flushing and EOS are how a flow stops on purpose, and not-linked is an
/// unused branch. Anything else is a failure.
fn is_fatal(flow: gst::FlowError) -> bool {
    !matches!(
        flow,
        gst::FlowError::Flushing | gst::FlowError::Eos | gst::FlowError::NotLinked
    )
}

fn descend(
    element: &gst::Element,
    visited: &mut HashSet<gst::Pad>,
    depth: usize,
) -> Option<FirstFlowError> {
    if depth >= MAX_DEPTH {
        return None;
    }
    for pad in element.src_pads() {
        if !visited.insert(pad.clone()) {
            continue;
        }
        let Err(flow) = pad.last_flow_result() else {
            continue;
        };
        if !is_fatal(flow) {
            continue;
        }
        // The peer's element got the buffer and handed the error back. If
        // something below it holds a fatal result too, that is the culprit.
        let peer = peer_element(&pad);
        if let Some(peer) = &peer {
            if let Some(deeper) = descend(peer, visited, depth + 1) {
                return Some(deeper);
            }
        }
        let culprit = peer.as_ref().unwrap_or(element);
        return Some(FirstFlowError {
            element_path: element_path(culprit),
            element_name: culprit.name().to_string(),
            pad_name: pad.name().to_string(),
            flow,
        });
    }
    None
}

/// The element on the other side of `pad`, through any ghost pads.
fn peer_element(pad: &gst::Pad) -> Option<gst::Element> {
    let mut peer = pad.peer()?;
    for _ in 0..MAX_DEPTH {
        // A sink-side proxy pad (a bin's sink ghost pad, or the inside of its
        // src ghost pad) hands over to its internal pad's peer.
        let next = match peer.downcast_ref::<gst::ProxyPad>() {
            Some(proxy) if peer.direction() == gst::PadDirection::Sink => {
                proxy.internal().and_then(|internal| internal.peer())
            }
            _ => break,
        };
        peer = next?;
    }
    peer.parent_element()
}

fn element_path(element: &gst::Element) -> String {
    let mut names = vec![element.name().to_string()];
    let mut parent = element.parent();
    while let Some(p) = parent {
        names.push(p.name().to_string());
        parent = p.parent();
    }
    names.reverse();
    names.join("/")
}
