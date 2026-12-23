fn main() {
    // 控件风格固定下来：缺省值随平台变（macOS 上是 cupertino），自带的输入框会和自绘控件对不上
    let config = slint_build::CompilerConfiguration::new().with_style("fluent".into());
    slint_build::compile_with_config("ui/app.slint", config).unwrap();
}
