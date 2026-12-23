"""Limit Alba decoder memory with overlapping audio sections."""
import copy


def window_decoder(model):
    import onnx
    from onnx import TensorProto, helper

    core_frames = 64
    prefix = "alba_window_"
    decoder = [node for node in model.graph.node if node.name.startswith("/dec/")]
    if not decoder or decoder[0].name != "/dec/conv_pre/Conv" or decoder[-1].name != "/dec/Tanh":
        raise RuntimeError("The Alba decoder structure has changed")
    latent, audio = decoder[0].input[0], decoder[-1].output[0]
    decoder_outputs = {name for node in decoder for name in node.output}
    if any(name.startswith(prefix) for node in model.graph.node for name in (*node.input, *node.output)):
        raise RuntimeError("The Alba model already contains decoder sections")
    if any(name in decoder_outputs - {audio} for node in model.graph.node
           if not node.name.startswith("/dec/") for name in node.input):
        raise RuntimeError("An Alba decoder intermediate has an external consumer")

    depends = {latent}
    attributes = {}
    hop = 1
    for node in decoder:
        values = {value.name: helper.get_attribute_value(value) for value in node.attribute}
        attributes[node.name] = values
        if node.op_type in ("Conv", "ConvTranspose"):
            kernel = values.get("kernel_shape", [])
            pads = values.get("pads", [0, 0])
            if (len(kernel) != 1 or len(pads) != 2 or "output_shape" in values
                    or values.get("auto_pad", b"NOTSET") != b"NOTSET"):
                raise RuntimeError("Alba decoder sections require explicit one-dimensional padding")
            dilation = values.get("dilations", [1])[0]
            stride = values.get("strides", [1])[0]
            if node.op_type == "Conv":
                valid = stride == 1 and sum(pads) == dilation * (kernel[0] - 1)
            else:
                valid = (dilation * (kernel[0] - 1) + 1
                         + values.get("output_padding", [0])[0] == stride + sum(pads))
                hop *= stride
            if not valid:
                raise RuntimeError("An Alba decoder operation changes the expected audio length")
        elif node.op_type not in ("Add", "Div", "LeakyRelu", "Tanh", "Constant"):
            raise RuntimeError(f"Unsupported Alba decoder operation: {node.op_type}")
        if any(name in depends for name in node.input):
            depends.update(node.output)

    # Find all latent frames that can affect one core, including every residual
    # branch. Core boundaries align with the complete decoder upsampling ratio.
    required = {audio: (0, core_frames * hop)}
    for node in reversed(decoder):
        spans = [required[name] for name in node.output if name in required]
        if not spans:
            continue
        left, right = min(span[0] for span in spans), max(span[1] for span in spans)
        values = attributes[node.name]
        if node.op_type in ("Conv", "ConvTranspose"):
            kernel = values["kernel_shape"][0]
            dilation = values.get("dilations", [1])[0]
            pad = values.get("pads", [0])[0]
            stride = values.get("strides", [1])[0]
            if node.op_type == "Conv":
                left, right = left * stride - pad, (right - 1) * stride - pad + dilation * (kernel - 1) + 1
            else:
                left, right = -(-(left + pad - dilation * (kernel - 1)) // stride), (right - 1 + pad) // stride + 1
        for name in node.input:
            if name in depends:
                previous = required.get(name, (left, right))
                required[name] = min(previous[0], left), max(previous[1], right)
    left, right = required[latent]
    context = max(0, -left, right - core_frames)

    outer, body, constants = [], [], []

    def constant(name, dtype, shape, values, outer_scope=False):
        name = prefix + name
        tensor = helper.make_tensor(name, dtype, shape, values)
        (model.graph.initializer if outer_scope else constants).append(tensor)
        return name

    def operation(kind, inputs, name, outer_scope=False, **values):
        name = prefix + name
        (outer if outer_scope else body).append(helper.make_node(kind, inputs, [name], name=name, **values))
        return name

    def vector(value, name):
        return operation("Unsqueeze", [value, axes0], name)

    zero = constant("zero", TensorProto.INT64, [], [0], True)
    core = constant("core", TensorProto.INT64, [], [core_frames])
    halo = constant("context", TensorProto.INT64, [], [context])
    scale = constant("hop", TensorProto.INT64, [], [hop])
    axes0 = constant("axes0", TensorProto.INT64, [1], [0])
    axis2 = constant("axis2", TensorProto.INT64, [1], [2])
    index = constant("length_index", TensorProto.INT64, [], [2], True)
    empty = constant("empty_audio", TensorProto.FLOAT, [1, 1, 0], [], True)
    shape = operation("Shape", [latent], "latent_shape", True)
    total = operation("Gather", [shape, index], "total_frames", True, axis=0)
    condition = operation("Less", [zero, total], "has_audio", True)
    iteration, condition_in, audio_in = (prefix + name for name in ("iteration", "condition_in", "audio_in"))
    start = operation("Mul", [iteration, core], "start")
    next_start = operation("Add", [start, core], "next_start")
    wanted_left = operation("Sub", [start, halo], "wanted_left")
    negative = operation("Less", [wanted_left, zero], "left_is_negative")
    left = operation("Where", [negative, zero, wanted_left], "left")
    wanted_right = operation("Add", [next_start, halo], "wanted_right")
    exceeds = operation("Less", [total, wanted_right], "right_exceeds_length")
    right = operation("Where", [exceeds, total, wanted_right], "right")
    section = operation("Slice", [latent, vector(left, "left_vector"), vector(right, "right_vector"), axis2], "latent_section")
    for original in decoder:
        node = copy.deepcopy(original)
        for position, name in enumerate(node.input):
            if name == latent:
                node.input[position] = section
        body.append(node)
    crop_start = operation("Sub", [start, left], "crop_start_frames")
    crop_end = operation("Sub", [next_start, left], "crop_end_frames")
    crop_start = operation("Mul", [crop_start, scale], "crop_start_samples")
    crop_end = operation("Mul", [crop_end, scale], "crop_end_samples")
    core_audio = operation("Slice", [audio, vector(crop_start, "crop_start_vector"),
                                     vector(crop_end, "crop_end_vector"), axis2], "core_audio")
    joined = operation("Concat", [audio_in, core_audio], "joined_audio", axis=2)
    condition_out = operation("Less", [next_start, total], "continue")
    graph = helper.make_graph(body, prefix + "body", [
        helper.make_tensor_value_info(iteration, TensorProto.INT64, []),
        helper.make_tensor_value_info(condition_in, TensorProto.BOOL, []),
        helper.make_tensor_value_info(audio_in, TensorProto.FLOAT, [1, 1, "previous_samples"])], [
        helper.make_tensor_value_info(condition_out, TensorProto.BOOL, []),
        helper.make_tensor_value_info(joined, TensorProto.FLOAT, [1, 1, "accumulated_samples"])], initializer=constants)
    # The frame count also gives a finite upper bound on the number of cores.
    outer.append(helper.make_node("Loop", [total, condition, empty], [audio], name=prefix + "loop", body=graph))
    nodes, inserted = [], False
    for node in model.graph.node:
        if node.name.startswith("/dec/"):
            if not inserted:
                nodes.extend(outer)
                inserted = True
        else:
            nodes.append(copy.deepcopy(node))
    retained = [copy.deepcopy(value) for value in model.graph.value_info if value.name not in decoder_outputs]
    del model.graph.node[:]
    model.graph.node.extend(nodes)
    del model.graph.value_info[:]
    model.graph.value_info.extend(retained)
    onnx.checker.check_model(model)
    return {"core_frames": core_frames, "context_frames": context, "samples_per_frame": hop}
