fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=proto/stripe.proto");
    tonic_prost_build::configure()
        .skip_debug([".spitzli.stripe.v1.Session"])
        .type_attribute(".", "#[derive(serde::Deserialize)]")
        .type_attribute(".", "#[derive(serde::Serialize)]")
        .enum_attribute(".", "#[serde(rename_all = \"snake_case\")]")
        .field_attribute(
            "Product.sale_mode",
            "#[serde(deserialize_with = \"super::sale_mode\")]",
        )
        .field_attribute(
            "Product.checkout_ui",
            "#[serde(deserialize_with = \"super::checkout_ui\")]",
        )
        .compile_protos(&["proto/stripe.proto"], &["proto"])?;
    Ok(())
}
