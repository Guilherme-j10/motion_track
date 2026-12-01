use std::sync::Arc;

use gpui_kit::*;
use gpui_kit::{base::StyledExt, component::label::Label};
use tokio::sync::watch::Receiver;

use crate::inference::{InferOutput, normalize_points};

pub struct MainWindow {
    pub device: String,
    frame: Option<Arc<RenderImage>>,
    points: Option<Vec<InferOutput>>,
}

impl MainWindow {
    pub fn new(
        device: String,
        mut receiver_frame: Receiver<Option<Arc<RenderImage>>>,
        mut receiver_points: Receiver<Option<Vec<InferOutput>>>,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.spawn(async move |this, app| {
            while receiver_frame.changed().await.is_ok() {
                let new_frame = receiver_frame.borrow_and_update().clone();

                this.update(app, |view, cx| {
                    if let Some(old) = std::mem::replace(&mut view.frame, new_frame) {
                        cx.drop_image(old, None); // libera o frame antigo da GPU
                    }
                    cx.notify();
                })?;
            }

            anyhow::Ok(())
        })
        .detach();

        cx.spawn(async move |this, app| {
            while receiver_points.changed().await.is_ok() {
                let new_points = receiver_points.borrow_and_update().clone();

                this.update(app, |view, cx| {
                    view.points = new_points;
                    cx.notify();
                })?;
            }

            anyhow::Ok(())
        })
        .detach();

        Self {
            device,
            frame: None,
            points: None,
        }
    }
}

impl Render for MainWindow {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let points = self.points.clone();

        div()
            .size_full()
            .flex()
            .flex_col()
            .justify_start()
            .items_center()
            .bg(rgb(0x0a0a0a))
            .p(px(10.))
            .child(
                div()
                    .w_full()
                    .p(px(10.))
                    .bg(rgb(0x131313))
                    .flex()
                    .justify_start()
                    .items_center()
                    .child(
                        Label::new("Device selected:")
                            .text_color(rgb(0x8c8c8c))
                            .font_medium()
                            .mr(px(5.0)),
                    )
                    .child(Label::new(self.device.clone()).text_color(rgb(0xffffff))),
            )
            .child(
                div()
                    .size_full()
                    .relative()
                    .mt(px(10.))
                    .child(match &self.frame {
                        Some(frame) => img(frame.clone())
                            .size_full()
                            .object_fit(ObjectFit::Contain)
                            .into_any_element(),
                        None => Label::new("Aguardando câmera...").into_any_element(),
                    })
                    .child(
                        canvas(
                            move |bounds, _, _| (bounds, points),
                            |_, (bounds, points), window, _| {
                                if let Some(points) = points {
                                    let mut path = PathBuilder::stroke(px(1.0));
                                    let x = bounds.origin.x;
                                    let y = bounds.origin.y;

                                    for p in points {
                                        let (mut nx1, mut ny1) =
                                            normalize_points(p.bounding_box.x1, p.bounding_box.y1);
                                        let (mut nx2, mut ny2) =
                                            normalize_points(p.bounding_box.x2, p.bounding_box.y2);

                                        nx1 = nx1 * bounds.size.width.as_f32();
                                        nx2 = nx2 * bounds.size.width.as_f32();

                                        ny1 = ny1 * bounds.size.height.as_f32();
                                        ny2 = ny2 * bounds.size.height.as_f32();

                                        path.move_to(point(x + px(nx1), y + px(ny1)));
                                        path.line_to(point(x + px(nx2), y + px(ny1)));
                                        path.line_to(point(x + px(nx2), y + px(ny2)));
                                        path.line_to(point(x + px(nx1), y + px(ny2)));

                                        path.close();

                                        for keypoint in p.key_points {
                                            let (mut kx, mut ky) =
                                                normalize_points(keypoint.x, keypoint.y);
                                            kx = kx * bounds.size.width.as_f32();
                                            ky = ky * bounds.size.height.as_f32();

                                            let radius = px(5.0);

                                            let circle = Bounds {
                                                origin: point(
                                                    bounds.origin.x + px(kx) - radius,
                                                    bounds.origin.y + px(ky) - radius,
                                                ),
                                                size: size(radius * 2.0, radius * 2.0),
                                            };

                                            window.paint_quad(
                                                fill(circle, rgb(0xff0000)).corner_radii(radius),
                                            );
                                        }
                                    }

                                    if let Ok(path) = path.build() {
                                        window.paint_path(path, rgb(0xff0000));
                                    }
                                }
                            },
                        )
                        .absolute()
                        .top_0()
                        .left_0()
                        .border_1()
                        .border_color(rgb(0xffffff))
                        .size_full(),
                    ),
            )
    }
}
