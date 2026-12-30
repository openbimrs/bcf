//! What a viewpoint document says of the view itself: camera, visibility,
//! colouring and clipping planes. The types are the writer's, so what is read
//! can be written again.

use crate::diagnostic::Tolerance;
use crate::markup::{parse_bool, read_component};
use crate::write::{Camera, ClippingPlane, Coloring, Projection, Vector3, Visibility};
use crate::xml::Node;

/// The view a `.bcfv` document describes, beside its
/// [`Visualization`][crate::Visualization].
///
/// Values are kept as stated: a field of view or a colour that the writer
/// refuses is read all the same.
#[derive(Debug, Clone, Default, PartialEq)]
#[non_exhaustive]
pub struct Scene {
    /// The camera. `None` when the document has none, or none that is whole.
    pub camera: Option<Camera>,
    /// Which components are shown. `None` when the document does not say, and
    /// for BCF 2.0, which states it per component.
    pub visibility: Option<Visibility>,
    /// Components drawn in a given colour, in document order. Empty for BCF
    /// 2.0, which states it per component.
    pub coloring: Vec<Coloring>,
    /// Planes cutting the view, in document order.
    pub clipping_planes: Vec<ClippingPlane>,
}

/// Reads the view of a `VisualizationInfo`; what is there but cannot be read
/// is left out and passed to `tolerate`.
pub(crate) fn interpret(root: &Node, target: &str, mut tolerate: impl FnMut(Tolerance)) -> Scene {
    let mut incomplete = |element: &'static str| {
        tolerate(Tolerance::UnreadableViewpointPart {
            target: target.to_owned(),
            element,
        });
    };

    let mut camera = None;
    for (element, scale) in [
        ("PerspectiveCamera", "FieldOfView"),
        ("OrthogonalCamera", "ViewToWorldScale"),
    ] {
        // The schemas allow one camera; with two, the first kind stands.
        if let (None, Some(node)) = (&camera, root.child(element)) {
            camera = read_camera(node, scale);
            if camera.is_none() {
                incomplete(element);
            }
        }
    }

    let components = root.child("Components");
    let visibility = components.and_then(|c| c.child("Visibility")).map(|v| {
        // Absent it is false in every version that has the element.
        let default_visibility = v.attr("DefaultVisibility").and_then(parse_bool) == Some(true);
        Visibility {
            default_visibility,
            exceptions: v.child("Exceptions").map(components_of).unwrap_or_default(),
        }
    });
    let coloring = components
        .and_then(|c| c.child("Coloring"))
        .into_iter()
        .flat_map(|c| c.children_named("Color"))
        .map(|c| Coloring {
            color: c.attr("Color").unwrap_or_default().trim().to_owned(),
            // 2.1 lists them directly, 3.0 under `Components`.
            components: components_of(c.child("Components").unwrap_or(c)),
        })
        .collect();

    let mut clipping_planes = Vec::new();
    for plane in root
        .child("ClippingPlanes")
        .into_iter()
        .flat_map(|p| p.children_named("ClippingPlane"))
    {
        match (vector(plane, "Location"), vector(plane, "Direction")) {
            (Some(location), Some(direction)) => clipping_planes.push(ClippingPlane {
                location,
                direction,
            }),
            _ => incomplete("ClippingPlane"),
        }
    }

    Scene {
        camera,
        visibility,
        coloring,
        clipping_planes,
    }
}

fn components_of(node: &Node) -> Vec<crate::Component> {
    node.children_named("Component")
        .map(read_component)
        .collect()
}

fn read_camera(node: &Node, scale: &str) -> Option<Camera> {
    let value = number(node, scale)?;
    Some(Camera {
        projection: if scale == "FieldOfView" {
            Projection::Perspective {
                field_of_view: value,
            }
        } else {
            Projection::Orthogonal {
                view_to_world_scale: value,
            }
        },
        view_point: vector(node, "CameraViewPoint")?,
        direction: vector(node, "CameraDirection")?,
        up_vector: vector(node, "CameraUpVector")?,
        aspect_ratio: number(node, "AspectRatio"),
    })
}

fn vector(node: &Node, name: &str) -> Option<Vector3> {
    let v = node.child(name)?;
    Some(Vector3::new(
        number(v, "X")?,
        number(v, "Y")?,
        number(v, "Z")?,
    ))
}

/// An `xs:double` that is a number.
fn number(node: &Node, name: &str) -> Option<f64> {
    node.child_text(name)?
        .parse()
        .ok()
        .filter(|n: &f64| n.is_finite())
}
