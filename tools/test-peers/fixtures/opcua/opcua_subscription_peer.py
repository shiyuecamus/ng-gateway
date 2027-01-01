"""Independent FreeOpcUa server with explicit subscription admission faults."""

import asyncio
import json
import signal
import sys

import asyncua
from asyncua import Server, ua
from asyncua.server.internal_session import InternalSession
from asyncua.server.binary_server_asyncio import OPCUAProtocol
from asyncua.server.uaprocessor import UaProcessor
from asyncua.ua.ua_binary import struct_from_binary


def observe_commissioning():
    """Record requests at the external asyncua service, before dispatch."""
    browse = InternalSession.browse
    call = InternalSession.call
    process = UaProcessor._process_message

    async def observed_request(processor, typeid, requesthdr, seqhdr, body):
        if typeid == ua.NodeId(ua.ObjectIds.GetEndpointsRequest_Encoding_DefaultBinary):
            print(json.dumps({"event": "getEndpoints"}), flush=True)
        elif typeid == ua.NodeId(ua.ObjectIds.FindServersRequest_Encoding_DefaultBinary):
            print(json.dumps({"event": "findServers"}), flush=True)
        return await process(processor, typeid, requesthdr, seqhdr, body)

    async def observed_browse(session, params):
        if session.external:
            print(json.dumps({"event": "browse", "nodes": [
                item.NodeId.to_string() for item in params.NodesToBrowse
            ]}), flush=True)
        return await browse(session, params)

    async def observed_call(session, params):
        if session.external:
            for item in params:
                print(json.dumps({
                    "event": "methodRequest",
                    "object": item.ObjectId.to_string(),
                    "method": item.MethodId.to_string(),
                    "inputs": [[arg.VariantType.name, str(arg.Value)]
                               for arg in item.InputArguments or []],
                }), flush=True)
        result = await call(session, params)
        if session.external:
            for row in result:
                print(json.dumps({
                    "event": "methodResult",
                    "status": row.StatusCode.value,
                    "outputs": [[arg.VariantType.name, str(arg.Value)]
                                for arg in row.OutputArguments or []],
                }), flush=True)
        return result

    UaProcessor._process_message = observed_request
    InternalSession.browse = observed_browse
    InternalSession.call = observed_call


async def create_methods(server, namespace, feedback):
    """Provide distinct same-name methods and an independent physical effect."""
    def argument(name, variant):
        arg = ua.Argument()
        arg.Name = name
        arg.DataType = ua.NodeId(variant.value)
        arg.ValueRank = -1
        arg.ArrayDimensions = []
        return arg

    async def apply(parent, setting, enabled):
        if (setting.VariantType != ua.VariantType.Int32
                or enabled.VariantType != ua.VariantType.Boolean):
            return ua.StatusCode(ua.StatusCodes.BadTypeMismatch)
        if enabled.Value:
            await feedback.write_value(setting)
        current = await feedback.read_value()
        print(json.dumps({"event": "methodApplied", "object": parent.to_string(),
                          "value": current}), flush=True)
        return [ua.Variant(9007199254740993, ua.VariantType.UInt64),
                ua.Variant(current, ua.VariantType.Int32)]

    async def reset(parent):
        await feedback.write_value(ua.Variant(0, ua.VariantType.Int32))
        print(json.dumps({"event": "methodApplied", "object": parent.to_string(),
                          "value": await feedback.read_value()}), flush=True)
        return []

    for identifier in ["PumpA", "PumpB"]:
        device = await server.nodes.objects.add_object(
            ua.NodeId(identifier, namespace), ua.QualifiedName(identifier, namespace))
        await device.add_method(
            ua.NodeId(identifier + ".Apply", namespace), ua.QualifiedName("Apply", namespace),
            apply, [argument("setting", ua.VariantType.Int32),
                    argument("enabled", ua.VariantType.Boolean)],
            [argument("serial", ua.VariantType.UInt64),
             argument("current", ua.VariantType.Int32)])
        await device.add_method(
            ua.NodeId(identifier + ".Reset", namespace), ua.QualifiedName("Reset", namespace),
            reset, [], [])


async def create_structured_method(server, namespace):
    """Use the independent stack's dictionary, binary codec and Method dispatch."""
    from asyncua.common.structures104 import new_enum, new_struct, new_struct_field
    mode = await new_enum(server, namespace, "PumpMode", ["Idle", "Run", "Service"])
    enumeration = await mode.read_data_type_definition()
    enumeration.Fields[-1].Value = 7
    await mode.write_data_type_definition(enumeration)
    point, _ = await new_struct(server, namespace, "MotionPoint", [
        new_struct_field("Left", ua.VariantType.Int32),
        new_struct_field("Right", ua.VariantType.Int32),
        new_struct_field("Serial", ua.VariantType.UInt64)])
    samples = new_struct_field("Samples", ua.VariantType.UInt16, array=True)
    samples.ArrayDimensions = [3]
    label = new_struct_field("Label", ua.VariantType.String, optional=True)
    label.MaxStringLength = 8
    record, _ = await new_struct(server, namespace, "MotionRequest", [
        new_struct_field("Position", point), samples, label])
    await server.load_data_type_definitions()

    def param(name, node, dimensions=None):
        arg = ua.Argument()
        arg.Name = name
        arg.DataType = node
        arg.ValueRank = len(dimensions) if dimensions else -1
        arg.ArrayDimensions = dimensions or []
        return arg

    async def move(parent, request, choice, vector, *tail):
        item = request.Value
        if (not isinstance(item, ua.MotionRequest)
                or choice.VariantType != ua.VariantType.Int32
                or vector.VariantType != ua.VariantType.Int32
                or len(tail) > 1 or (tail and tail[0].VariantType != ua.VariantType.Int32)):
            return ua.StatusCode(ua.StatusCodes.BadTypeMismatch)
        bias = tail[0].Value if tail else 9
        print(json.dumps({"event": "typedEffect", "object": parent.to_string(),
                          "left": item.Position.Left, "right": item.Position.Right,
                          "serial": str(item.Position.Serial), "samples": item.Samples,
                          "label": item.Label, "mode": choice.Value, "vector": vector.Value,
                          "supplied": bool(tail), "bias": bias}), flush=True)
        return [ua.Variant(item, ua.VariantType.ExtensionObject),
                ua.Variant(choice.Value, ua.VariantType.Int32),
                ua.Variant([value + bias for value in vector.Value], ua.VariantType.Int32)]

    device = await server.nodes.objects.add_object(
        ua.NodeId("Mixer", namespace), ua.QualifiedName("Mixer", namespace))
    integer = ua.NodeId(ua.ObjectIds.Int32)
    method = await device.add_method(
        ua.NodeId("Mixer.Adjust", namespace), ua.QualifiedName("Adjust", namespace), move,
        [param("request", record.nodeid), param("mode", mode.nodeid), param("vector", integer, [3]),
         param("bias", integer)],
        [param("echo", record.nodeid), param("accepted", mode.nodeid), param("result", integer, [3])])
    bias = await method.add_variable(
        ua.NodeId("Mixer.Default", namespace), ua.QualifiedName("bias", namespace),
        ua.Variant(9, ua.VariantType.Int32))
    await method.add_reference(bias, ua.ObjectIds.HasOptionalInputArgumentDescription)

    async def change_order():
        definition = await point.read_data_type_definition()
        definition.Fields[0], definition.Fields[1] = definition.Fields[1], definition.Fields[0]
        await point.write_data_type_definition(definition)
        print(json.dumps({"event": "reordered", "fields": [field.Name for field in definition.Fields]}), flush=True)
    return change_order


def secure_operator(enrollment):
    """Only a private, test-owned challenge may enroll the temporary service."""
    import stat
    from hashlib import sha256
    from hmac import compare_digest
    from pathlib import Path
    from asyncua.server.user_managers import User, UserManager, UserRole
    path = Path(enrollment)
    info = path.lstat()
    if (path.name != "opcua-enrollment" or not stat.S_ISREG(info.st_mode)
            or info.st_mode & 0o077 or info.st_size != 64):
        raise ValueError("Missing private station enrollment")
    expected = path.read_text(encoding="ascii")
    path.unlink()

    class VerifiedOperator(UserManager):
        def get_user(self, iserver, username=None, password=None, certificate=None):
            accepted = bool(username == "bench-operator" and isinstance(password, str)
                            and compare_digest(password, expected) and certificate)
            print(json.dumps({"event": "login", "accepted": accepted,
                              "certificate": sha256(certificate or b"").hexdigest()}), flush=True)
            return User(role=UserRole.User) if accepted else None

    return VerifiedOperator()


async def secure_endpoint(server, authority):
    """An independent server identity generated in memory for this one test."""
    import base64
    import ipaddress
    from asyncua.crypto import cert_gen
    from cryptography import x509
    from datetime import datetime, timedelta, timezone
    from cryptography.hazmat.primitives import hashes, serialization

    uri = "urn:ng:independent:station"
    key = cert_gen.generate_private_key()
    sans = [x509.UniformResourceIdentifier(uri), x509.IPAddress(ipaddress.ip_address("127.0.0.1"))]
    usage = [x509.oid.ExtendedKeyUsageOID.SERVER_AUTH]
    if authority:
        # Preserve the generator's CA flag as the public negative case.
        certificate = cert_gen.generate_self_signed_app_certificate(
            key, "Independent station", {}, sans, usage, days=2)
    else:
        # The gateway accepts an exact, non-CA application pin, without CA signing rights.
        subject = x509.Name([x509.NameAttribute(x509.oid.NameOID.COMMON_NAME, "Independent station")])
        now = datetime.now(timezone.utc)
        certificate = (x509.CertificateBuilder()
            .subject_name(subject).issuer_name(subject).public_key(key.public_key())
            .serial_number(x509.random_serial_number())
            .not_valid_before(now - timedelta(minutes=1)).not_valid_after(now + timedelta(days=2))
            .add_extension(x509.SubjectAlternativeName(sans), critical=False)
            .add_extension(x509.BasicConstraints(ca=False, path_length=None), critical=True)
            .add_extension(x509.KeyUsage(digital_signature=True, content_commitment=True,
                                        key_encipherment=True, data_encipherment=True, key_agreement=False,
                                        key_cert_sign=False, crl_sign=False, encipher_only=False, decipher_only=False),
                           critical=True)
            .add_extension(x509.ExtendedKeyUsage(usage), critical=False)
            .add_extension(x509.SubjectKeyIdentifier.from_public_key(key.public_key()), critical=False)
            .add_extension(x509.AuthorityKeyIdentifier.from_issuer_public_key(key.public_key()), critical=False)
            .sign(key, hashes.SHA256()))
    await server.set_application_uri(uri)
    encoded = certificate.public_bytes(serialization.Encoding.DER)
    await server.load_certificate(encoded, format="der")
    await server.load_private_key(key.private_bytes(
        serialization.Encoding.DER, serialization.PrivateFormat.PKCS8, serialization.NoEncryption()), format="der")
    server.set_security_policy([ua.SecurityPolicyType.Basic256Sha256_SignAndEncrypt])
    server.set_security_IDs(["Username"])
    return base64.b64encode(encoded).decode("ascii")


async def main():
    if asyncua.__version__ != "1.1.5":
        raise RuntimeError("This peer requires the pinned asyncua 1.1.5 environment")
    port, mode, *arguments = sys.argv[1:]
    secure = mode in ('commissioningSecure', 'commissioningCA')
    if len(arguments) != int(secure):
        raise ValueError('Unexpected peer options')
    manager = secure_operator(arguments[0]) if secure else None
    if not sys.flags.isolated or not sys.dont_write_bytecode or sys.prefix == sys.base_prefix:
        raise RuntimeError("The independent peer requires an isolated -I -B virtual environment")
    print("NG_REFERENCE", json.dumps({
        "entry": sys.executable, "prefix": sys.prefix, "version": sys.version.split()[0],
        "cacheTag": sys.implementation.cache_tag, "isolated": bool(sys.flags.isolated),
        "noBytecode": sys.dont_write_bytecode, "library": asyncua.__version__,
        "modules": [asyncua.__file__, sys.modules["asyncua.client.client"].__file__,
                    sys.modules["asyncua.server.server"].__file__],
    }), file=sys.stderr, flush=True)
    if secure or mode in ["commissioning", "commissioningUi", "commissioningTyped", "commissioningChannel"]:
        observe_commissioning()
    if mode == "commissioningUi":
        # Intercept only the second completed Call. The stack executed the real
        # callback and produced its result, but never writes a response frame.
        original_reply = UaProcessor.send_response
        calls = 0

        def reply(processor, requesthandle, seqhdr, response, msgtype=ua.MessageType.SecureMessage):
            nonlocal calls
            if isinstance(response, ua.CallResponse):
                calls += 1
                if calls == 2:
                    result, = response.Results
                    print(json.dumps({"event": "withheldCallResponse", "request": requesthandle,
                                      "status": result.StatusCode.value}), flush=True)
                    return
            return original_reply(processor, requesthandle, seqhdr, response, msgtype)

        UaProcessor.send_response = reply
    if mode == "readWindow":
        original_received = OPCUAProtocol.data_received

        def received(protocol, data):
            original_received(protocol, data)
            print(json.dumps({"event": "receiveQueue", "size": protocol.messages.qsize()}), flush=True)

        OPCUAProtocol.data_received = received
    if mode == "uncorrelated":
        original_send = UaProcessor.send_response

        def send(processor, requesthandle, seqhdr, response, msgtype=ua.MessageType.SecureMessage):
            if isinstance(response, ua.ReadResponse):
                requesthandle = (requesthandle + 1) & 0xffffffff
                print(json.dumps({"event": "uncorrelatedReadHeader"}), flush=True)
            return original_send(processor, requesthandle, seqhdr, response, msgtype)

        UaProcessor.send_response = send
    if mode in ["healthy", "polling", "malformedAckResults", "commissioningChannel"]:
        original_process = UaProcessor._process_message
        original_response = UaProcessor.send_response

        def send_publish_response(processor, requesthandle, seqhdr, response,
                                  msgtype=ua.MessageType.SecureMessage):
            if isinstance(response, ua.PublishResponse):
                pending = getattr(processor, "_ng_publish_acknowledgements", {})
                acknowledgements = pending.pop(requesthandle, None)
                if acknowledgements is None:
                    raise RuntimeError("Publish response has no original acknowledgement request")
                if mode != "malformedAckResults":
                    # asyncua 1.1.5 applies ACKs but omits their Results. Derive
                    # each outcome from its actual pre-call retransmission queue;
                    # the ordinary service still performs every ACK side effect.
                    response.Parameters.Results = [ua.StatusCode(status)
                                                   for _, _, status in acknowledgements]
                    for subscription, sequence, status in acknowledgements:
                        if status == ua.StatusCodes.Good:
                            sub = processor.session.subscription_service.subscriptions.get(subscription)
                            if sub is not None and sequence in sub._not_acknowledged_results:
                                raise RuntimeError("Ordinary server failed to retire its acknowledged result")
                print(json.dumps({"event": "publishAcknowledgements",
                                  "requestHandle": requesthandle,
                                  "expectedResultCount": len(acknowledgements),
                                  "results": [status.value for status in response.Parameters.Results],
                                  "stockMalformedResults": mode == "malformedAckResults"}), flush=True)
            result = original_response(processor, requesthandle, seqhdr, response, msgtype)
            if mode == "commissioningChannel" and isinstance(response, ua.PublishResponse):
                # Observe the ordinary library's actual Publish payload after
                # transport submission. Keep-alives never count as notifications.
                message = response.Parameters.NotificationMessage
                for notice in message.NotificationData:
                    if not isinstance(notice, ua.DataChangeNotification):
                        raise RuntimeError("Unexpected non-data notification in the single-node test")
                    for item in notice.MonitoredItems:
                        data = item.Value
                        print(json.dumps({"event": "samplePublished",
                                          "subscription": response.Parameters.SubscriptionId,
                                          "sequence": message.SequenceNumber,
                                          "handle": item.ClientHandle,
                                          "source": data.SourceTimestamp.isoformat() if data.SourceTimestamp else None,
                                          "status": data.StatusCode.value,
                                          "type": data.Value.VariantType.name,
                                          "value": data.Value.Value}), flush=True)
            return result

        async def process(processor, typeid, requesthdr, seqhdr, body):
            observed_acks = []
            if mode == "commissioningChannel" and typeid == ua.NodeId(ua.ObjectIds.CreateSubscriptionRequest_Encoding_DefaultBinary):
                params = struct_from_binary(ua.CreateSubscriptionParameters, body.copy())
                print(json.dumps({"event": "requestedPublishing", "interval": params.RequestedPublishingInterval}), flush=True)
            if typeid == ua.NodeId(ua.ObjectIds.PublishRequest_Encoding_DefaultBinary) and processor.session:
                params = struct_from_binary(ua.PublishParameters, body.copy())
                pending = getattr(processor, "_ng_publish_acknowledgements", None)
                if pending is None:
                    pending = {}
                    processor._ng_publish_acknowledgements = pending
                if len(pending) >= 64 or requesthdr.RequestHandle in pending:
                    raise RuntimeError("Original Publish acknowledgement request bound exceeded")
                if len(params.SubscriptionAcknowledgements) > 64:
                    raise RuntimeError("Original Publish acknowledgement operation bound exceeded")
                outcomes = []
                for ack in params.SubscriptionAcknowledgements:
                    sub = processor.session.subscription_service.subscriptions.get(ack.SubscriptionId)
                    status = (ua.StatusCodes.BadSubscriptionIdInvalid if sub is None
                              else ua.StatusCodes.Good if ack.SequenceNumber in sub._not_acknowledged_results
                              else ua.StatusCodes.BadSequenceNumberUnknown)
                    outcomes.append((ack.SubscriptionId, ack.SequenceNumber, status))
                pending[requesthdr.RequestHandle] = outcomes
                if mode == "commissioningChannel":
                    observed_acks = outcomes
            result = await original_process(processor, typeid, requesthdr, seqhdr, body)
            for subscription, sequence, status in observed_acks:
                active = processor.session.subscription_service.subscriptions.get(subscription)
                print(json.dumps({"event": "sampleAcknowledged", "subscription": subscription,
                                  "sequence": sequence, "status": status,
                                  "retired": active is not None and sequence not in active._not_acknowledged_results}), flush=True)
            if typeid == ua.NodeId(ua.ObjectIds.PublishRequest_Encoding_DefaultBinary):
                print(json.dumps({"event": "publishQueue", "connection": id(processor),
                                  "queued": len(processor._publish_requests)}), flush=True)
            return result

        UaProcessor._process_message = process
        UaProcessor.send_response = send_publish_response
    stopped = asyncio.Event()
    reindex = asyncio.Event()
    subscription_fault = asyncio.Event()
    asyncio.get_running_loop().add_signal_handler(signal.SIGUSR1, reindex.set)
    asyncio.get_running_loop().add_signal_handler(signal.SIGUSR2, subscription_fault.set)
    for sig in [signal.SIGTERM, signal.SIGINT]:
        asyncio.get_running_loop().add_signal_handler(sig, stopped.set)
    values = {"First": 7, "Second": 7}
    types = {"First": ua.VariantType.Int32, "Second": ua.VariantType.Int32}
    if mode in ["readWindow", "tooManyOperations"]:
        for index in range(16):
            values[f"Wide{index}"] = index
            types[f"Wide{index}"] = ua.VariantType.Int32
    if mode in ["healthy", "polling"]:
        values.update({"Exact": 9007199254740993, "Unsigned": 18446744073709551615,
                       "Extended": "170141183460469231731687303715884105727"})
        types.update({"Exact": ua.VariantType.Int64, "Unsigned": ua.VariantType.UInt64,
                      "Extended": ua.VariantType.String})
    original_read = InternalSession.read
    original_write = InternalSession.write

    async def read(session, params):
        selected = [item for item in params.NodesToRead if item.NodeId.Identifier in values]
        if mode.startswith("commissioning"):
            metadata = [[item.NodeId.to_string(), int(item.AttributeId)] for item in selected
                        if item.AttributeId != ua.AttributeIds.Value]
            if session.external and metadata:
                print(json.dumps({"event": "readAttributes", "items": metadata}), flush=True)
            selected = [item for item in selected if item.AttributeId == ua.AttributeIds.Value]
        names = [item.NodeId.to_string() for item in selected]
        if session.external and names:
            print(json.dumps({"event": "readValues", "nodes": names}), flush=True)
            if mode == "readWindow":
                await asyncio.sleep(0.12)
            if mode == "tooManyOperations" and len(names) > 2:
                raise ua.UaStatusCodeError(ua.StatusCodes.BadTooManyOperations)
        return await original_read(session, params)

    async def write(session, params):
        names = [item.NodeId.to_string() for item in params.NodesToWrite
                 if item.NodeId.Identifier in values]
        if session.external and names:
            print(json.dumps({"event": "writeValues", "nodes": names}), flush=True)
        return await original_write(session, params)

    # Trace the actual external service boundary, preserving the library handlers.
    InternalSession.read = read
    InternalSession.write = write
    reordered = False
    while not stopped.is_set():
        server = Server(user_manager=manager)
        await server.init()
        server.set_endpoint(f"opc.tcp://127.0.0.1:{port}/")
        if secure:
            public_certificate = await secure_endpoint(server, mode == 'commissioningCA')
        else:
            server.set_security_policy([ua.SecurityPolicyType.NoSecurity])
        if mode == "commissioningTyped":
            await server.set_application_uri("urn:ng:typed-station")
        if mode == "commissioningChannel":
            await server.set_application_uri("urn:ng:new-channel")
        if reordered:
            other = await server.register_namespace("urn:ng:a4:different-device")
            await server.nodes.objects.add_variable(
                ua.NodeId("First", other), "Different physical device", ua.Variant(999, ua.VariantType.Int32)
            )
        namespace = await server.register_namespace("urn:ng:a4:physical-device")
        nodes = {}
        for name, value in values.items():
            if mode == "rejected" and name == "Second":
                continue
            node = await server.nodes.objects.add_variable(
                ua.NodeId(name, namespace), name, ua.Variant(value, types[name])
            )
            if name != "Second":
                await node.set_writable()
            nodes[name] = node
        if mode in ["commissioning", "commissioningUi"]:
            await create_methods(server, namespace, nodes["Second"])
        if mode == "commissioningTyped":
            change_order = await create_structured_method(server, namespace)
        if mode == "capacity":
            await server.get_node(ua.ObjectIds.Server_ServerCapabilities_MaxMonitoredItems).write_value(
                ua.Variant(1, ua.VariantType.UInt32)
            )
        if mode == "readWindow":
            await server.get_node(ua.ObjectIds.Server_ServerCapabilities_OperationLimits_MaxNodesPerRead).write_value(
                ua.Variant(1, ua.VariantType.UInt32)
            )
        if mode in ["healthy", "polling"]:
            for identifier, value in [
                (ua.ObjectIds.Server_ServerCapabilities_MaxSubscriptionsPerSession, 5),
                (ua.ObjectIds.Server_ServerCapabilities_MaxMonitoredItemsPerSubscription, 1),
                (ua.ObjectIds.Server_ServerCapabilities_OperationLimits_MaxMonitoredItemsPerCall, 1),
            ]:
                await server.get_node(identifier).write_value(ua.Variant(value, ua.VariantType.UInt32))
        service = server.iserver.subscription_service
        original_create = service.create_monitored_items

        async def create(params):
            print(json.dumps({"event": "createItems", "nodes": [
                item.ItemToMonitor.NodeId.to_string() for item in params.ItemsToCreate
            ]}), flush=True)
            if mode == "delayed":
                await asyncio.sleep(5)
            results = await original_create(params)
            if mode == "commissioningChannel":
                metadata = service.subscriptions[params.SubscriptionId].data
                for item, result in zip(params.ItemsToCreate, results, strict=True):
                    request = item.RequestedParameters
                    print(json.dumps({
                        "event": "negotiatedItem", "node": item.ItemToMonitor.NodeId.to_string(),
                        "subscription": params.SubscriptionId, "item": result.MonitoredItemId,
                        "handle": request.ClientHandle, "requestedSampling": request.SamplingInterval,
                        "requestedQueue": request.QueueSize, "discardOldest": request.DiscardOldest,
                        "sampling": result.RevisedSamplingInterval, "queue": result.RevisedQueueSize,
                        "publishing": metadata.RevisedPublishingInterval,
                    }), flush=True)
            print(json.dumps({"event": "createdItems", "statuses": [
                result.StatusCode.value for result in results
            ]}), flush=True)
            return results

        # The ordinary library owns the codec, session, subscription and data.
        # Only the selected delayed-response fault wraps its service call.
        service.create_monitored_items = create
        async with server:
            print(json.dumps({"event": "ready", "library": asyncua.__version__,
                              "namespace": namespace, "mode": mode}), flush=True)
            if secure:
                print(json.dumps({"event": "serverCertificate", "der": public_certificate}), flush=True)
            while not stopped.is_set() and not reindex.is_set():
                tasks = [asyncio.create_task(event.wait())
                         for event in [stopped, reindex, subscription_fault]]
                try:
                    await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)
                    if subscription_fault.is_set():
                        subscription_fault.clear()
                        if mode == "commissioningChannel":
                            await nodes["First"].write_value(ua.Variant(1234, ua.VariantType.Int32))
                            print(json.dumps({"event": "externalChange", "value": await nodes["First"].read_value()}), flush=True)
                            continue
                        if mode == "commissioningTyped":
                            await change_order()
                            continue
                        active = list(service.subscriptions.values())
                        if not active:
                            raise RuntimeError("No native subscription is available for the status fault")
                        await active[-1].enqueue_statuschange(ua.StatusCode(ua.StatusCodes.BadTimeout))
                        print(json.dumps({"event": "subscriptionStatusFault"}), flush=True)
                finally:
                    for task in tasks:
                        task.cancel()
                    await asyncio.gather(*tasks, return_exceptions=True)
            values.update({name: await node.read_value() for name, node in nodes.items()})
            # Stop accepting new clients before asyncua drains the existing ones.
            # The context exit closes their transports before waiting for the listener.
            if server.bserver is None or server.bserver._server is None:
                raise RuntimeError("The owned OPC UA listener is unavailable")
            server.bserver._server.close()
        reordered = True
        reindex.clear()


if __name__ == "__main__":
    asyncio.run(main())
