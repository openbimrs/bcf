//! What a viewpoint says of its view is read as it was written.

use openbim_bcf::write::{
    self, Camera, ClippingPlane, Coloring, Document, Extensions, Projection, Snapshot,
    TargetVersion, Topic, Vector3, Viewpoint, Visibility,
};
use openbim_bcf::{Component, Limits, Tolerance};
use std::io::{Cursor, Write};

const TOPIC: &str = "7b0e7a52-0d6a-4b52-9c2e-3a1f6f0f2a11";
const VIEW: &str = "0f7f4c9e-2f7c-4d6b-8e61-5b1f0c7f9d22";
const WALL: &str = "3cUkl32yn9qRSPvBJVyWw5";
const PNG: &[u8] = b"\x89PNG\r\n\x1a\nnot really";

fn document(version: TargetVersion, viewpoint: Viewpoint) -> Document {
    Document {
        version,
        extensions: matches!(version, TargetVersion::V3_0).then(|| Extensions {
            topic_types: vec!["Clash".into()],
            topic_statuses: vec!["Open".into()],
            ..Extensions::default()
        }),
        topics: vec![Topic {
            guid: TOPIC.into(),
            title: "Duct through wall".into(),
            topic_type: Some("Clash".into()),
            topic_status: Some("Open".into()),
            creation_date: "2026-12-30T10:00:00Z".into(),
            creation_author: "ada@example.org".into(),
            viewpoints: vec![viewpoint],
            ..Topic::default()
        }],
    }
}

#[test]
fn a_view_is_read_as_it_was_written() {
    let cameras = [
        (
            TargetVersion::V2_1,
            Projection::Perspective {
                field_of_view: 60.0,
            },
            None,
        ),
        (
            TargetVersion::V3_0,
            Projection::Orthogonal {
                view_to_world_scale: 12.5,
            },
            Some(1.5),
        ),
    ];
    for (version, projection, aspect_ratio) in cameras {
        let viewpoint = Viewpoint {
            guid: VIEW.into(),
            selection: vec![Component::ifc(WALL)],
            camera: Some(Camera {
                projection,
                view_point: Vector3::new(1.0, -2.5, 1e-3),
                direction: Vector3::new(0.0, 1.0, 0.0),
                up_vector: Vector3::new(0.0, 0.0, 1.0),
                aspect_ratio,
            }),
            visibility: Some(Visibility {
                default_visibility: false,
                exceptions: vec![Component::ifc(WALL)],
            }),
            coloring: vec![Coloring {
                color: "FF0000".into(),
                components: vec![Component::ifc(WALL)],
            }],
            clipping_planes: vec![ClippingPlane {
                location: Vector3::new(0.0, 0.0, 3.0),
                direction: Vector3::new(0.0, 0.0, 1.0),
            }],
            snapshot: Some(Snapshot::png(PNG)),
        };
        let bytes = write::to_vec(&document(version, viewpoint.clone())).unwrap();
        let archive = openbim_bcf::read_slice(&bytes).unwrap();
        assert_eq!(archive.diagnostics(), []);
        let topic = archive.topics().next().unwrap();
        let view = &topic.viewpoints[0];
        let scene = archive.scene(topic, view).unwrap();
        assert_eq!(scene.camera, viewpoint.camera);
        assert_eq!(scene.visibility, viewpoint.visibility);
        assert_eq!(scene.coloring, viewpoint.coloring);
        assert_eq!(scene.clipping_planes, viewpoint.clipping_planes);

        let snapshot = archive
            .entry(topic, view.snapshot.as_deref().unwrap())
            .unwrap();
        assert_eq!(
            openbim_bcf::read_entry(&bytes, snapshot)
                .unwrap()
                .as_deref(),
            Some(PNG)
        );
        assert_eq!(openbim_bcf::read_entry(&bytes, "other.png").unwrap(), None);
        let small = Limits {
            max_entry_uncompressed: 4,
            ..Limits::default()
        };
        assert!(openbim_bcf::read_entry_with(&bytes, snapshot, small).is_err());
    }
}

#[test]
fn a_part_that_is_not_whole_is_left_out_and_reported() {
    let view = br#"<VisualizationInfo Guid="v">
      <PerspectiveCamera>
        <CameraViewPoint><X>1</X><Y>2</Y><Z>NaN</Z></CameraViewPoint>
        <CameraDirection><X>0</X><Y>1</Y><Z>0</Z></CameraDirection>
        <CameraUpVector><X>0</X><Y>0</Y><Z>1</Z></CameraUpVector>
        <FieldOfView>60</FieldOfView>
      </PerspectiveCamera>
      <ClippingPlanes>
        <ClippingPlane><Location><X>0</X><Y>0</Y><Z>0</Z></Location></ClippingPlane>
        <ClippingPlane>
          <Location><X>0</X><Y>0</Y><Z>0</Z></Location>
          <Direction><X>0</X><Y>0</Y><Z>1</Z></Direction>
        </ClippingPlane>
      </ClippingPlanes>
    </VisualizationInfo>"#;
    let markup = br#"<Markup><Topic Guid="t1"><Title>x</Title></Topic>
      <Viewpoints Guid="v"><Viewpoint>v.bcfv</Viewpoint></Viewpoints></Markup>"#;
    let mut bytes = Vec::new();
    let mut zip = zip::ZipWriter::new(Cursor::new(&mut bytes));
    let options: zip::write::FileOptions<'_, '_, ()> = zip::write::FileOptions::default();
    for (name, content) in [("t1/markup.bcf", &markup[..]), ("t1/v.bcfv", &view[..])] {
        zip.start_file(name, options).unwrap();
        zip.write_all(content).unwrap();
    }
    zip.finish().unwrap();

    let archive = openbim_bcf::read_slice(&bytes).unwrap();
    let topic = archive.topics().next().unwrap();
    let scene = archive.scene(topic, &topic.viewpoints[0]).unwrap();
    assert_eq!((scene.camera, scene.clipping_planes.len()), (None, 1));
    let left_out: Vec<&str> = archive
        .diagnostics()
        .iter()
        .filter_map(|d| match &d.tolerance {
            Tolerance::UnreadableViewpointPart { element, .. } => Some(*element),
            _ => None,
        })
        .collect();
    assert_eq!(left_out, ["PerspectiveCamera", "ClippingPlane"]);
}
