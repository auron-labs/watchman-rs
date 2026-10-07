def _concat_impl(ctx):
    output = ctx.actions.declare_output("combined.txt")
    ctx.actions.run(
        cmd_args(
            "/bin/sh",
            "-c",
            "out=$1; shift; cat \"$@\" > \"$out\"",
            "concat",
            output.as_output(),
            *ctx.attrs.srcs,
        ),
        category = "concat",
    )
    return [DefaultInfo(default_output = output)]


concat = rule(
    impl = _concat_impl,
    attrs = {"srcs": attrs.list(attrs.source())},
)
