//! 可选 SVG 解析、归一化光栅化与单色着染支持（需启用 `svg` feature）。

use tiny_skia::{Pixmap, Transform};

use crate::color::Color;
use crate::error::CanvasError;
use crate::geometry::Size;
use crate::image::Image;

/// 已光栅化的 SVG 图标资源，可直接反复贴图或按任意颜色单色着染。
#[derive(Debug, Clone)]
pub struct SvgIcon {
    image: Image,
}

impl SvgIcon {
    /// 解析 SVG 字节并按目标尺寸等比居中光栅化（按实际可见边界归一化，忽略不一致的 viewBox 留白）。
    ///
    /// # Errors
    /// 当目标宽高为 0、SVG 语法无效或可见内容为空时返回错误。
    pub fn from_bytes(svg: &[u8], width: u32, height: u32) -> Result<Self, CanvasError> {
        Self::from_bytes_padded(svg, width, height, 0.0)
    }

    /// 解析 SVG 字节并预留指定内边距后居中光栅化（按含描边的实际可见边界归一化，避免描边被裁切）。
    ///
    /// # Errors
    /// 当目标尺寸不足、SVG 语法无效或可见内容为空时返回错误。
    pub fn from_bytes_padded(
        svg: &[u8],
        width: u32,
        height: u32,
        padding: f32,
    ) -> Result<Self, CanvasError> {
        Self::render_svg(svg, width, height, padding, false)
    }

    /// 解析 SVG 字节并严格尊重其原始 `viewBox` 视觉网格居中光栅化（保留同套图标统一的线宽与视觉体量）。
    ///
    /// 若描边略微超出 `viewBox`，会自动向外并集扩展包围盒，确保边缘绝不被裁平。
    ///
    /// # Errors
    /// 当目标尺寸不足、SVG 语法无效或可见内容为空时返回错误。
    pub fn from_viewbox_padded(
        svg: &[u8],
        width: u32,
        height: u32,
        padding: f32,
    ) -> Result<Self, CanvasError> {
        Self::render_svg(svg, width, height, padding, true)
    }

    fn render_svg(
        svg: &[u8],
        width: u32,
        height: u32,
        padding: f32,
        respect_viewbox: bool,
    ) -> Result<Self, CanvasError> {
        if width == 0 || height == 0 {
            return Err(CanvasError::InvalidDimensions { width, height });
        }
        let pad = padding.max(0.0);
        let avail_w = width as f32 - pad * 2.0;
        let avail_h = height as f32 - pad * 2.0;
        if avail_w <= 0.0 || avail_h <= 0.0 {
            return Err(CanvasError::InvalidParameter(
                "SVG 内边距超过画布可用尺寸".to_owned(),
            ));
        }

        let tree = resvg::usvg::Tree::from_data(
            svg,
            &resvg::usvg::Options::default(),
            &resvg::usvg::Resolvers::default(),
        )
        .map_err(|err| CanvasError::SvgFailed(err.to_string()))?;
        let stroke_bounds = tree
            .root()
            .abs_stroke_bounding_box()
            .or_else(|| tree.root().abs_bounding_box())
            .ok_or_else(|| CanvasError::SvgFailed("SVG 可见内容尺寸为空".to_owned()))?;
        if stroke_bounds.width() <= 0.0 || stroke_bounds.height() <= 0.0 {
            return Err(CanvasError::SvgFailed("SVG 可见内容尺寸为空".to_owned()));
        }

        let (box_x, box_y, box_w, box_h) = if respect_viewbox {
            let vb = tree.size();
            let vb_w = vb.width();
            let vb_h = vb.height();
            // 仅当图形在原始 viewBox 内占合理视觉比例时尊重 viewBox，防止极小图形缩成一点。
            let coverage =
                (stroke_bounds.width() / vb_w.max(1.0)).max(stroke_bounds.height() / vb_h.max(1.0));
            if vb_w > 0.0 && vb_h > 0.0 && coverage >= 0.4 {
                let min_x = stroke_bounds.left().min(0.0);
                let min_y = stroke_bounds.top().min(0.0);
                let max_x = stroke_bounds.right().max(vb_w);
                let max_y = stroke_bounds.bottom().max(vb_h);
                (min_x, min_y, max_x - min_x, max_y - min_y)
            } else {
                (
                    stroke_bounds.x(),
                    stroke_bounds.y(),
                    stroke_bounds.width(),
                    stroke_bounds.height(),
                )
            }
        } else {
            (
                stroke_bounds.x(),
                stroke_bounds.y(),
                stroke_bounds.width(),
                stroke_bounds.height(),
            )
        };

        let scale = (avail_w / box_w).min(avail_h / box_h);
        let tx = (width as f32 - box_w * scale) / 2.0 - box_x * scale;
        let ty = (height as f32 - box_h * scale) / 2.0 - box_y * scale;
        let transform = Transform::from_row(scale, 0.0, 0.0, scale, tx, ty);

        let mut pixmap =
            Pixmap::new(width, height).ok_or(CanvasError::InvalidDimensions { width, height })?;
        resvg::render(&tree, transform, &mut pixmap.as_mut());

        Ok(Self {
            image: Image { pixmap },
        })
    }

    /// 返回图标尺寸。
    #[must_use]
    pub fn size(&self) -> Size {
        self.image.size()
    }

    /// 返回图标宽度（像素）。
    #[must_use]
    pub fn width(&self) -> u32 {
        self.image.width()
    }

    /// 返回图标高度（像素）。
    #[must_use]
    pub fn height(&self) -> u32 {
        self.image.height()
    }

    /// 返回底层预乘位图引用。
    #[must_use]
    pub fn as_image(&self) -> &Image {
        &self.image
    }

    /// 消费当前图标并返回底层位图。
    #[must_use]
    pub fn into_image(self) -> Image {
        self.image
    }

    /// 保留 SVG 光栅化后的抗锯齿透明通道，将所有像素统一着染为指定颜色（适合单色状态图标）。
    #[must_use]
    pub fn tinted(&self, color: Color) -> Image {
        let mut pixmap = self.image.pixmap.clone();
        let tint_r = u32::from(color.r);
        let tint_g = u32::from(color.g);
        let tint_b = u32::from(color.b);
        let tint_a = u32::from(color.a);

        for px in pixmap.data_mut().as_chunks_mut::<4>().0 {
            let src_a = u32::from(px[3]);
            let a = (src_a * tint_a + 127) / 255;
            if a == 0 {
                px.fill(0);
            } else {
                // 直接计算预乘颜色分量并限制 <= a。
                let a_u8 = a as u8;
                px[0] = (((tint_r * a + 127) / 255) as u8).min(a_u8);
                px[1] = (((tint_g * a + 127) / 255) as u8).min(a_u8);
                px[2] = (((tint_b * a + 127) / 255) as u8).min(a_u8);
                px[3] = a_u8;
            }
        }
        Image { pixmap }
    }
}
