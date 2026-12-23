fn main() {
    // 控件风格固定下来：缺省值随平台变（macOS 上是 cupertino），自带的输入框会和自绘控件对不上
    let config = slint_build::CompilerConfiguration::new()
        .with_style("fluent".into())
        // 译文编进可执行文件，不依赖系统的 gettext。语境缺省是组件名，同一个词要在每个组件里各写一条，
        // 关掉；需要区分的地方显式写 @tr("语境" => "…")
        .with_bundled_translations("translations")
        .with_default_translation_context(slint_build::DefaultTranslationContext::None);
    slint_build::compile_with_config("ui/app.slint", config).unwrap();
}
