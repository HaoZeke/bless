fn main() {
    println!("cargo:rerun-if-changed=schema/bless_receipt.capnp");
    capnpc::CompilerCommand::new()
        .src_prefix("schema")
        .file("schema/bless_receipt.capnp")
        .run()
        .expect("capnp receipt schema compilation failed");

    #[cfg(feature = "serve")]
    {
        println!("cargo:rerun-if-changed=schema/bless_log.capnp");
        capnpc::CompilerCommand::new()
            .src_prefix("schema")
            .file("schema/bless_log.capnp")
            .run()
            .expect("capnp log schema compilation failed");
    }
}
