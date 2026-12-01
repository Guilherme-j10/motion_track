pub mod image;

#[derive(Debug, Default, Clone)]
pub struct InferOutput {
    pub bounding_box: BoundingBox,
    pub score: f32,
    pub key_points: Vec<KeyPoint>
}

#[derive(Debug, Default, Clone)]
pub struct BoundingBox {
    pub x1: f32,
    pub y1: f32,
    pub x2: f32,
    pub y2: f32,
}

#[derive(Debug, Default, Clone)]
pub struct KeyPoint {
    pub x: f32,
    pub y: f32,
    pub visibility: f32,
}

pub fn normalize_points(x: f32, y: f32) -> (f32, f32) {
    // this need to come from a dynamic way
    let vertical_padding = 140.0; 
    let horizontal_padding = 0.0;
    let input_frame_width = 640;
    let input_frame_height = 360;

    let y = y - vertical_padding;
    let x = x - horizontal_padding;

    (x / input_frame_width as f32, y / input_frame_height as  f32)
}