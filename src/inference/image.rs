use std::f32::consts::PI;

use anyhow::{anyhow, bail};
use image::{
    DynamicImage, ImageBuffer, Rgb,
    imageops::{self, FilterType},
};
use ort::{ep, inputs, session::Session, value::TensorRef};
use tokio::sync::watch::{Receiver, Sender};
use tokio_util::sync::CancellationToken;
use tracing::error;

use crate::{
    inference::{BoundingBox, InferOutput, KeyPoint},
    utils::{LastFrameType, MODEL_RESOLUTION},
};

const PALM_RESOLUTION: u32 = 192;
const HAND_RESOLUTION: u32 = 224;

const PALM_SCORE_THRESHOLD: f32 = 0.5;
const PALM_NMS_THRESHOLD: f32 = 0.3;
const HAND_SCORE_THRESHOLD: f32 = 0.5;
const SAME_HAND_THRESHOLD: f32 = 0.5;
const MAX_HANDS: usize = 2;

// points of the hand that belong to the palm (wrist + base of the fingers)
const PALM_LANDMARKS: [usize; 12] = [0, 1, 2, 3, 5, 6, 9, 10, 13, 14, 17, 18];

// palm detected by the first model, in MODEL_RESOLUTION pixels
#[derive(Debug, Clone)]
struct Palm {
    bounding_box: BoundingBox,
    score: f32,
    // 7 points of the palm, 0 = wrist, 2 = middle finger base
    key_points: Vec<(f32, f32)>,
}

// rotated square around the hand, used to crop the image for the second model
#[derive(Debug, Clone)]
struct HandRegion {
    center_x: f32,
    center_y: f32,
    size: f32,
    rotation: f32,
}

pub struct InferLayer {
    cancel_token: CancellationToken,
    last_frame_channel: Receiver<LastFrameType>,
    palm_session: Session,
    hand_session: Session,
    anchors: Vec<(f32, f32)>,
    // hands found in the last frame, so we don't need the palm model again
    tracked_hands: Vec<(HandRegion, BoundingBox)>,
}

impl InferLayer {
    pub fn new(token: CancellationToken, channel: Receiver<LastFrameType>) -> anyhow::Result<Self> {
        let env = ort::init().build()?;

        let palm_session = Session::builder(&env)?
            .with_execution_providers([ep::CUDA::default().build()])
            .map_err(|e| anyhow!(e.to_string()))?
            .commit_from_file("models/palm_detection_mediapipe_2023feb.onnx")?;

        let hand_session = Session::builder(&env)?
            .with_execution_providers([ep::CUDA::default().build()])
            .map_err(|e| anyhow!(e.to_string()))?
            .commit_from_file("models/handpose_estimation_mediapipe_2023feb.onnx")?;

        Ok(Self {
            palm_session,
            hand_session,
            anchors: create_palm_anchors(),
            tracked_hands: Vec::new(),
            cancel_token: token,
            last_frame_channel: channel,
        })
    }

    pub fn prepare_frame(
        &self,
        last_frame: LastFrameType,
    ) -> Option<ImageBuffer<Rgb<u8>, Vec<u8>>> {
        if let Some((frame, resolution)) = last_frame {
            // mediapipe models were trained with black padding
            let mut buffer_image = ImageBuffer::<Rgb<u8>, Vec<u8>>::from_pixel(
                MODEL_RESOLUTION.0,
                MODEL_RESOLUTION.1,
                Rgb([0, 0, 0]),
            );

            let mut frame_image = DynamicImage::ImageRgba8(frame).into_rgb8();
            if let Some(res) = resolution {
                // fast_resize_image crate
                frame_image = imageops::resize(
                    &frame_image,
                    res.width_x,
                    res.height_y,
                    FilterType::Triangle,
                );
            }

            imageops::overlay(
                &mut buffer_image,
                &frame_image,
                0,
                (MODEL_RESOLUTION.1 / 2 - (frame_image.height() / 2)) as i64,
            );

            return Some(buffer_image);
        }

        None
    }

    pub fn run_engine(
        &mut self,
        sender_points: Sender<Option<Vec<InferOutput>>>,
    ) -> anyhow::Result<()> {
        loop {
            if self.cancel_token.is_cancelled() {
                break;
            }

            match self.last_frame_channel.has_changed() {
                Ok(status) => {
                    if !status {
                        continue;
                    }

                    let last_frame = self.last_frame_channel.borrow_and_update().clone();
                    let prepared_frame = self.prepare_frame(last_frame);

                    if let Some(frame) = prepared_frame {
                        let output_payload = self.find_hands(&frame)?;

                        if let Err(e) = sender_points.send(Some(output_payload)) {
                            error!("{e}");
                        };
                    }
                }
                Err(e) => {
                    self.cancel_token.cancel();
                    bail!("Receiver last frame channel error: {e}");
                }
            }
        }

        Ok(())
    }

    fn find_hands(
        &mut self,
        frame: &ImageBuffer<Rgb<u8>, Vec<u8>>,
    ) -> anyhow::Result<Vec<InferOutput>> {
        // start with the hands we already know from the last frame
        let mut regions: Vec<HandRegion> = Vec::new();
        for (region, _) in &self.tracked_hands {
            regions.push(region.clone());
        }

        // only look for new hands when we are not tracking all of them
        if self.tracked_hands.len() < MAX_HANDS {
            let palms = self.detect_palms(frame)?;

            for palm in palms {
                let already_tracked = self.tracked_hands.iter().any(|(_, hand_box)| {
                    intersection_over_union(hand_box, &palm.bounding_box) > 0.
                });

                if !already_tracked {
                    regions.push(hand_region_from_palm(&palm));
                }
            }
        }

        let mut output_payload: Vec<InferOutput> = Vec::new();
        self.tracked_hands.clear();

        for region in regions {
            if let Some(infer_output) = self.detect_hand(frame, &region)? {
                // two regions can end up on the same hand
                let same_hand = output_payload.iter().any(|other| {
                    intersection_over_union(&other.bounding_box, &infer_output.bounding_box)
                        > SAME_HAND_THRESHOLD
                });

                if same_hand || output_payload.len() == MAX_HANDS {
                    continue;
                }

                self.tracked_hands.push((
                    hand_region_from_landmarks(&infer_output.key_points),
                    infer_output.bounding_box.clone(),
                ));
                output_payload.push(infer_output);
            }
        }

        Ok(output_payload)
    }

    // first model: find where the palms are in the frame
    fn detect_palms(&mut self, frame: &ImageBuffer<Rgb<u8>, Vec<u8>>) -> anyhow::Result<Vec<Palm>> {
        let small_frame = imageops::resize(
            frame,
            PALM_RESOLUTION,
            PALM_RESOLUTION,
            FilterType::Triangle,
        );

        // this model uses NHWC (channels at the end)
        let mut input = ndarray::Array4::<f32>::zeros((
            1,
            PALM_RESOLUTION as usize,
            PALM_RESOLUTION as usize,
            3,
        ));

        for (x, y, pixel) in small_frame.enumerate_pixels() {
            let [r, g, b] = pixel.0;

            input[[0, y as _, x as _, 0]] = (r as f32) / 255.;
            input[[0, y as _, x as _, 1]] = (g as f32) / 255.;
            input[[0, y as _, x as _, 2]] = (b as f32) / 255.;
        }

        let tensor = TensorRef::from_array_view(&input)?;
        let outputs = self.palm_session.run(inputs![tensor])?;
        // [1, 2016, 18] -> box (4) + 7 key points (14), relative to the anchor
        let regressors = outputs[0].try_extract_array::<f32>()?.into_owned();
        // [1, 2016, 1]
        let scores = outputs[1].try_extract_array::<f32>()?.into_owned();

        let palm_resolution = PALM_RESOLUTION as f32;
        // the palm model sees the 640x640 frame resized to 192x192
        let scale = MODEL_RESOLUTION.0 as f32;

        let mut palms: Vec<Palm> = Vec::new();

        for (line, (anchor_x, anchor_y)) in self.anchors.iter().enumerate() {
            let score = sigmoid(scores[[0, line, 0]]);

            if score < PALM_SCORE_THRESHOLD {
                continue;
            }

            let center_x = regressors[[0, line, 0]] / palm_resolution + anchor_x;
            let center_y = regressors[[0, line, 1]] / palm_resolution + anchor_y;
            let width = regressors[[0, line, 2]] / palm_resolution;
            let height = regressors[[0, line, 3]] / palm_resolution;

            let mut key_points = Vec::new();
            for point in 0..7 {
                let x = regressors[[0, line, 4 + point * 2]] / palm_resolution + anchor_x;
                let y = regressors[[0, line, 4 + point * 2 + 1]] / palm_resolution + anchor_y;

                key_points.push((x * scale, y * scale));
            }

            palms.push(Palm {
                bounding_box: BoundingBox {
                    x1: (center_x - width / 2.) * scale,
                    y1: (center_y - height / 2.) * scale,
                    x2: (center_x + width / 2.) * scale,
                    y2: (center_y + height / 2.) * scale,
                },
                score,
                key_points,
            });
        }

        Ok(non_max_suppression(palms))
    }

    // second model: find the 21 points of the hand inside the rotated region
    fn detect_hand(
        &mut self,
        frame: &ImageBuffer<Rgb<u8>, Vec<u8>>,
        region: &HandRegion,
    ) -> anyhow::Result<Option<InferOutput>> {
        let hand_resolution = HAND_RESOLUTION as f32;

        let mut input = ndarray::Array4::<f32>::zeros((
            1,
            HAND_RESOLUTION as usize,
            HAND_RESOLUTION as usize,
            3,
        ));

        // for each pixel of the crop, find where it comes from in the frame
        for y in 0..HAND_RESOLUTION {
            for x in 0..HAND_RESOLUTION {
                let (frame_x, frame_y) =
                    region_to_frame(region, x as f32 + 0.5, y as f32 + 0.5, hand_resolution);
                let [r, g, b] = sample_pixel(frame, frame_x, frame_y);

                input[[0, y as _, x as _, 0]] = r / 255.;
                input[[0, y as _, x as _, 1]] = g / 255.;
                input[[0, y as _, x as _, 2]] = b / 255.;
            }
        }

        let tensor = TensorRef::from_array_view(&input)?;
        let outputs = self.hand_session.run(inputs![tensor])?;
        // [1, 63] -> 21 points (x, y, z) in pixels of the 224x224 crop
        let landmarks = outputs[0].try_extract_array::<f32>()?.into_owned();
        // [1, 1] -> how sure the model is that there is a hand in the crop
        let score = outputs[1].try_extract_array::<f32>()?.into_owned()[[0, 0]];

        if score < HAND_SCORE_THRESHOLD {
            return Ok(None);
        }

        let mut infer_output = InferOutput {
            score,
            ..Default::default()
        };

        let mut x1 = f32::MAX;
        let mut y1 = f32::MAX;
        let mut x2 = f32::MIN;
        let mut y2 = f32::MIN;

        for point in 0..21 {
            let crop_x = landmarks[[0, point * 3]];
            let crop_y = landmarks[[0, point * 3 + 1]];

            let (x, y) = region_to_frame(region, crop_x, crop_y, hand_resolution);

            x1 = x1.min(x);
            y1 = y1.min(y);
            x2 = x2.max(x);
            y2 = y2.max(y);

            infer_output.key_points.push(KeyPoint {
                x,
                y,
                visibility: score,
            });
        }

        infer_output.bounding_box = BoundingBox { x1, y1, x2, y2 };

        Ok(Some(infer_output))
    }
}

// the palm model has 2016 fixed positions (anchors) in the image:
// grid 24x24 with 2 anchors per cell + grid 12x12 with 6 anchors per cell
fn create_palm_anchors() -> Vec<(f32, f32)> {
    let mut anchors = Vec::new();

    for (grid_size, anchors_per_cell) in [(24, 2), (12, 6)] {
        for y in 0..grid_size {
            for x in 0..grid_size {
                let anchor_x = (x as f32 + 0.5) / grid_size as f32;
                let anchor_y = (y as f32 + 0.5) / grid_size as f32;

                for _ in 0..anchors_per_cell {
                    anchors.push((anchor_x, anchor_y));
                }
            }
        }
    }

    anchors
}

// angle that makes the hand stand up (wrist down, fingers up)
fn hand_rotation(wrist: (f32, f32), middle: (f32, f32)) -> f32 {
    let rotation = PI / 2. - (-(middle.1 - wrist.1)).atan2(middle.0 - wrist.0);

    // keep it between -PI and PI
    rotation - 2. * PI * ((rotation + PI) / (2. * PI)).floor()
}

// build the rotated square that covers the whole hand, starting from the palm
fn hand_region_from_palm(palm: &Palm) -> HandRegion {
    let rotation = hand_rotation(palm.key_points[0], palm.key_points[2]);

    let palm_box = &palm.bounding_box;
    let width = palm_box.x2 - palm_box.x1;
    let height = palm_box.y2 - palm_box.y1;
    let center_x = (palm_box.x1 + palm_box.x2) / 2.;
    let center_y = (palm_box.y1 + palm_box.y2) / 2.;

    // move the center half palm "up" (in the direction of the fingers)
    let center_x = center_x + 0.5 * height * rotation.sin();
    let center_y = center_y - 0.5 * height * rotation.cos();

    // make it big enough to fit the fingers
    let size = width.max(height) * 2.6;

    HandRegion {
        center_x,
        center_y,
        size,
        rotation,
    }
}

// build the region for the next frame using the points of this frame
fn hand_region_from_landmarks(key_points: &[KeyPoint]) -> HandRegion {
    let point = |index: usize| (key_points[index].x, key_points[index].y);

    // middle of the hand = average of index, middle and ring finger bases
    let (index_x, index_y) = point(5);
    let (middle_x, middle_y) = point(9);
    let (ring_x, ring_y) = point(13);
    let middle = (
        ((index_x + ring_x) / 2. + middle_x) / 2.,
        ((index_y + ring_y) / 2. + middle_y) / 2.,
    );

    let rotation = hand_rotation(point(0), middle);
    let cos = rotation.cos();
    let sin = rotation.sin();

    // box around the palm points, measured with the hand standing up
    let mut x1 = f32::MAX;
    let mut y1 = f32::MAX;
    let mut x2 = f32::MIN;
    let mut y2 = f32::MIN;

    for index in PALM_LANDMARKS {
        let (x, y) = point(index);
        let rotated_x = x * cos + y * sin;
        let rotated_y = -x * sin + y * cos;

        x1 = x1.min(rotated_x);
        y1 = y1.min(rotated_y);
        x2 = x2.max(rotated_x);
        y2 = y2.max(rotated_y);
    }

    let width = x2 - x1;
    let height = y2 - y1;
    let rotated_center_x = (x1 + x2) / 2.;
    let rotated_center_y = (y1 + y2) / 2.;

    // back to the frame
    let center_x = rotated_center_x * cos - rotated_center_y * sin;
    let center_y = rotated_center_x * sin + rotated_center_y * cos;

    // move the center a little "up" (in the direction of the fingers)
    let center_x = center_x + 0.1 * height * sin;
    let center_y = center_y - 0.1 * height * cos;

    let size = width.max(height) * 2.;

    HandRegion {
        center_x,
        center_y,
        size,
        rotation,
    }
}

// convert a point of the crop (0..crop_size) to a point of the frame
fn region_to_frame(region: &HandRegion, x: f32, y: f32, crop_size: f32) -> (f32, f32) {
    let relative_x = (x / crop_size - 0.5) * region.size;
    let relative_y = (y / crop_size - 0.5) * region.size;

    let cos = region.rotation.cos();
    let sin = region.rotation.sin();

    let frame_x = region.center_x + relative_x * cos - relative_y * sin;
    let frame_y = region.center_y + relative_x * sin + relative_y * cos;

    (frame_x, frame_y)
}

// bilinear sample, outside the frame is black
fn sample_pixel(frame: &ImageBuffer<Rgb<u8>, Vec<u8>>, x: f32, y: f32) -> [f32; 3] {
    let x = x - 0.5;
    let y = y - 0.5;

    let x0 = x.floor();
    let y0 = y.floor();
    let weight_x = x - x0;
    let weight_y = y - y0;

    let get = |px: f32, py: f32| -> [f32; 3] {
        if px < 0. || py < 0. || px >= frame.width() as f32 || py >= frame.height() as f32 {
            return [0., 0., 0.];
        }

        let [r, g, b] = frame.get_pixel(px as u32, py as u32).0;
        [r as f32, g as f32, b as f32]
    };

    let top_left = get(x0, y0);
    let top_right = get(x0 + 1., y0);
    let bottom_left = get(x0, y0 + 1.);
    let bottom_right = get(x0 + 1., y0 + 1.);

    let mut result = [0.; 3];
    for channel in 0..3 {
        let top = top_left[channel] * (1. - weight_x) + top_right[channel] * weight_x;
        let bottom = bottom_left[channel] * (1. - weight_x) + bottom_right[channel] * weight_x;

        result[channel] = top * (1. - weight_y) + bottom * weight_y;
    }

    result
}

// many anchors find the same palm, keep only the best one of each group
fn non_max_suppression(mut palms: Vec<Palm>) -> Vec<Palm> {
    palms.sort_by(|a, b| b.score.total_cmp(&a.score));

    let mut selected: Vec<Palm> = Vec::new();

    for palm in palms {
        let overlaps = selected.iter().any(|kept| {
            intersection_over_union(&kept.bounding_box, &palm.bounding_box) > PALM_NMS_THRESHOLD
        });

        if !overlaps {
            selected.push(palm);
        }

        if selected.len() == MAX_HANDS {
            break;
        }
    }

    selected
}

fn intersection_over_union(a: &BoundingBox, b: &BoundingBox) -> f32 {
    let width = (a.x2.min(b.x2) - a.x1.max(b.x1)).max(0.);
    let height = (a.y2.min(b.y2) - a.y1.max(b.y1)).max(0.);
    let intersection = width * height;

    let area_a = (a.x2 - a.x1) * (a.y2 - a.y1);
    let area_b = (b.x2 - b.x1) * (b.y2 - b.y1);

    intersection / (area_a + area_b - intersection)
}

fn sigmoid(value: f32) -> f32 {
    1. / (1. + (-value.clamp(-100., 100.)).exp())
}
