//! 编解码与音画数据：屏幕/输入的平台抽象（[`screen`]）、VP9 视频编解码（[`video`]）、
//! 编解码器工厂抽象（[`codec`]）与音频数据面抽象（[`audio`]）。
//!
//! 本组只描述「画面与声音如何表示、编码、解码和交给上层」，不驱动会话循环；
//! 成员模块经 crate 根的同名别名对外暴露，路径与平铺时代保持一致。

pub mod audio;
pub mod codec;
pub mod screen;
pub mod video;
