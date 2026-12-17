use eframe::egui::{pos2, vec2, Color32, Painter, Pos2, Rect, Shape, Stroke, StrokeKind};

#[derive(Clone, Copy)]
pub(super) enum Icon {
    Home,
    Open,
    Edit,
    Create,
    Merge,
    Compress,
    Clock,
    Folder,
    Grid,
    Local,
    Spark,
    Reorder,
    Rotate,
    Extract,
    Images,
    Settings,
    Arrow,
}

pub(super) fn paint(painter: &Painter, icon: Icon, center: Pos2, size: f32, color: Color32) {
    let f = size / 24.0;
    let point = |x: f32, y: f32| center + vec2((x - 12.0) * f, (y - 12.0) * f);
    let stroke = Stroke::new((1.65 * f).max(1.25), color);
    let path = |painter: &Painter, points: &[(f32, f32)]| {
        let origin = pos2(center.x - 12.0 * f, center.y - 12.0 * f);
        painter.add(Shape::line(
            points
                .iter()
                .map(|&(x, y)| origin + vec2(x * f, y * f))
                .collect(),
            stroke,
        ));
    };
    let box_at = |x: f32, y: f32, w: f32, h: f32, r: u8| {
        let rect = Rect::from_min_size(
            center + vec2((x - 12.0) * f, (y - 12.0) * f),
            vec2(w * f, h * f),
        );
        painter.rect_stroke(rect, r, stroke, StrokeKind::Inside);
    };
    match icon {
        Icon::Home => {
            path(painter, &[(2., 11.), (12., 3.), (22., 11.)]);
            path(
                painter,
                &[
                    (5., 10.),
                    (5., 21.),
                    (10., 21.),
                    (10., 15.),
                    (14., 15.),
                    (14., 21.),
                    (19., 21.),
                    (19., 10.),
                ],
            );
        }
        Icon::Open => {
            box_at(3., 3., 18., 18., 4);
            path(painter, &[(7., 12.), (17., 12.)]);
            path(painter, &[(12., 7.), (12., 17.)]);
        }
        Icon::Edit => {
            path(
                painter,
                &[
                    (3., 20.),
                    (5., 14.),
                    (16., 3.),
                    (21., 8.),
                    (10., 19.),
                    (3., 20.),
                ],
            );
            path(painter, &[(13., 6.), (18., 11.)]);
            path(painter, &[(12., 21.), (22., 21.)]);
        }
        Icon::Create | Icon::Reorder => {
            path(
                painter,
                &[
                    (11., 21.),
                    (5., 21.),
                    (4., 20.),
                    (4., 4.),
                    (5., 3.),
                    (13., 3.),
                    (19., 9.),
                    (19., 13.),
                ],
            );
            path(painter, &[(13., 3.), (13., 9.), (19., 9.)]);
            if matches!(icon, Icon::Create) {
                path(painter, &[(16., 14.), (16., 22.)]);
                path(painter, &[(12., 18.), (20., 18.)]);
            } else {
                path(painter, &[(15., 16.), (21., 16.), (19., 14.)]);
                path(painter, &[(21., 20.), (15., 20.), (17., 22.)]);
            }
        }
        Icon::Merge => {
            path(
                painter,
                &[
                    (8., 16.),
                    (4., 16.),
                    (3., 15.),
                    (3., 4.),
                    (4., 3.),
                    (14., 3.),
                    (15., 4.),
                    (15., 8.),
                ],
            );
            box_at(9., 9., 12., 12., 3);
        }
        Icon::Compress => {
            for corner in [
                &[(9., 4.), (4., 4.), (4., 9.)][..],
                &[(15., 4.), (20., 4.), (20., 9.)],
                &[(4., 15.), (4., 20.), (9., 20.)],
                &[(20., 15.), (20., 20.), (15., 20.)],
            ] {
                path(painter, corner);
            }
            path(painter, &[(8., 8.), (11., 11.), (8., 11.)]);
            path(painter, &[(16., 16.), (13., 13.), (16., 13.)]);
        }
        Icon::Clock => {
            painter.circle_stroke(center, 8.5 * f, stroke);
            path(painter, &[(12., 7.), (12., 12.), (16., 14.)]);
        }
        Icon::Folder => path(
            painter,
            &[
                (3., 7.),
                (4., 6.),
                (9., 6.),
                (11., 9.),
                (20., 9.),
                (21., 10.),
                (21., 19.),
                (20., 20.),
                (4., 20.),
                (3., 19.),
                (3., 7.),
            ],
        ),
        Icon::Grid => {
            for (x, y) in [(3., 3.), (13., 3.), (3., 13.), (13., 13.)] {
                box_at(x, y, 8., 8., 2);
            }
        }
        Icon::Local => {
            box_at(4., 3., 16., 13., 3);
            path(
                painter,
                &[
                    (4., 16.),
                    (2., 20.),
                    (3., 21.),
                    (21., 21.),
                    (22., 20.),
                    (20., 16.),
                ],
            );
        }
        Icon::Spark => path(
            painter,
            &[
                (12., 2.),
                (15., 9.),
                (22., 12.),
                (15., 15.),
                (12., 22.),
                (9., 15.),
                (2., 12.),
                (9., 9.),
                (12., 2.),
            ],
        ),
        Icon::Rotate => {
            painter.circle_stroke(center + vec2(0.0, f), 8.0 * f, stroke);
            path(painter, &[(12., 2.), (12., 7.)]);
        }
        Icon::Extract => {
            path(painter, &[(5., 12.), (5., 20.), (19., 20.), (19., 12.)]);
            path(painter, &[(12., 15.), (12., 3.), (8., 7.)]);
            path(painter, &[(12., 3.), (16., 7.)]);
        }
        Icon::Images => {
            box_at(3., 4., 18., 16., 3);
            path(
                painter,
                &[(4., 17.), (9., 12.), (13., 16.), (16., 13.), (20., 17.)],
            );
            painter.circle_stroke(point(15., 9.), 1.6 * f, stroke);
        }
        Icon::Settings => {
            painter.circle_stroke(center, 7.2 * f, stroke);
            painter.circle_stroke(center, 2.6 * f, stroke);
            for i in 0..8 {
                let v = eframe::egui::Vec2::angled(i as f32 * std::f32::consts::TAU / 8.0);
                painter.line_segment([center + v * (7.2 * f), center + v * (10.0 * f)], stroke);
            }
        }
        Icon::Arrow => {
            path(painter, &[(4., 12.), (19., 12.)]);
            path(painter, &[(14., 7.), (19., 12.), (14., 17.)]);
        }
    }
}
