//! CSS 特性覆盖度测试集（Feature Matrix Test Suite）：
//! 按 8 大类别同时校验 `verve-dom`（选择器/级联/计算值）与 `verve-layout`（盒几何/命中测试/绘制原语），
//! 既对已实现特性做防回归守护，又对部分实现/未实现特性输出精确缺口清单并在未来实现时自动提示升级。

mod common;
mod css_matrix;

use css_matrix::{Category, run_category, run_full_report};

#[test]
fn css_matrix_selectors() {
    common::on_page(|| run_category(Category::Selectors));
}

#[test]
fn css_matrix_cascade() {
    common::on_page(|| run_category(Category::Cascade));
}

#[test]
fn css_matrix_values() {
    common::on_page(|| run_category(Category::Values));
}

#[test]
fn css_matrix_box_visual() {
    common::on_page(|| run_category(Category::BoxVisual));
}

#[test]
fn css_matrix_positioning() {
    common::on_page(|| run_category(Category::Positioning));
}

#[test]
fn css_matrix_layout_modes() {
    common::on_page(|| run_category(Category::LayoutModes));
}

#[test]
fn css_matrix_text_lists() {
    common::on_page(|| run_category(Category::TextLists));
}

#[test]
fn css_matrix_transform_anim() {
    common::on_page(|| run_category(Category::TransformAnim));
}

#[test]
fn css_feature_matrix_report() {
    common::on_page(run_full_report);
}
