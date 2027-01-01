"""Verify gateway clocks and scoped control through an independent FreeOpcUa client."""

import asyncio
import json
import re
import sys
import time

import asyncua
from asyncua import Client, ua
from asyncua.ua.ua_binary import struct_to_binary


async def control(endpoint, namespace, path, mode):
    """Observe node scope through the independent client. Never retry a write."""
    if namespace != "urn:ng:iec:points" or path != "tb-iec-loopback/TB IEC IED/trip":
        raise ValueError("Unexpected IEC control fixture")
    # Reattachment only restores data membership. This write-only node must
    # remain absent until the engineer separately grants control again.
    hidden = mode in {"absent", "ungranted"}
    async with Client(endpoint, timeout=10) as client:
        index = await client.get_namespace_index(namespace)
        if index == 0:
            raise ValueError("Application namespace cannot be the standard namespace")
        node = client.get_node(ua.NodeId(path, index))
        attributes = [ua.AttributeIds.NodeId, ua.AttributeIds.AccessLevel,
                      ua.AttributeIds.UserAccessLevel, ua.AttributeIds.Value]
        values = await node.read_attributes(attributes)
        if len(values) != len(attributes):
            raise RuntimeError("Incomplete OPC UA Read response")
        statuses = [item.StatusCode.value for item in values]
        # The control is write-only. Browse proves its name and identity without relying
        # on access to the Value attribute. The single service result proves write access.
        cursor = client.nodes.objects
        trail = []
        for name in ["NG-Gateway", *path.split("/")]:
            refs = await cursor.get_children_descriptions()
            named = [ref for ref in refs if ref.BrowseName.Name == name
                     and ref.BrowseName.NamespaceIndex == index]
            if hidden and name == "trip":
                if named:
                    raise RuntimeError("A revoked node is still browseable")
                break
            if len(named) != 1:
                raise RuntimeError(f"Ambiguous control path at {name}: {len(named)}")
            reference = named[0]
            if reference.NodeId.NamespaceIndex != index:
                raise RuntimeError("Browse left the assigned point namespace")
            cursor = client.get_node(reference.NodeId)
            trail.append(name)
        result = dict(namespace=namespace, node=path, index=index, mode=mode, statuses=statuses,
                      browse=trail, writeResults=[], valueMask=None)
        if hidden:
            if statuses != [ua.StatusCodes.BadNodeIdUnknown] * len(attributes):
                raise RuntimeError(f"Revoked control node is visible: {statuses}")
        else:
            if cursor.nodeid.Identifier != path or reference.NodeClass != ua.NodeClass.Variable:
                raise RuntimeError("Browse did not resolve the selected control variable")
            if statuses != [ua.StatusCodes.BadUserAccessDenied] * len(attributes):
                raise RuntimeError(f"Write-only node Read policy changed: {statuses}")
            if mode == "write":
                write = ua.WriteValue()
                write.NodeId = node.nodeid
                write.AttributeId = ua.AttributeIds.Value
                # FreeOpcUa normally supplies a Good status. This server permits Value alone.
                write.Value = ua.DataValue(ua.Variant(True, ua.VariantType.Boolean), StatusCode_=None)
                result["valueMask"] = struct_to_binary(write.Value)[0]
                if result["valueMask"] != 1:
                    raise RuntimeError("Expected a Value-only OPC UA Write")
                print("OPC UA Read", json.dumps(result), file=sys.stderr, flush=True)
                parameters = ua.WriteParameters()
                parameters.NodesToWrite = [write]
                responses = await client.uaclient.write(parameters)
                result["writeResults"] = [item.value for item in responses]
                print("OPC UA Write", json.dumps(result["writeResults"]), file=sys.stderr, flush=True)
                if result["writeResults"] != [ua.StatusCodes.Good]:
                    raise RuntimeError(f"Control not acknowledged: {result['writeResults']}")
        print(json.dumps(result), flush=True)


async def commissioned(endpoint, namespace, path, mode):
    """Independently verify the exact northward field, access bits and actual value."""
    expected = {
        "commission-restricted": ("setpoint", 1, 29),
        "commission-granted": ("setpoint", 3, 29),
        "commission-resubscribed": ("setpoint", 1, 29),
        "commission-regranted": ("setpoint", 3, 29),
        "commission-revoked": ("setpoint", 1, 29),
        "commission-applied": ("feedback", 1, 53),
        "commission-cleared": ("feedback", 1, 0),
        "commission-station101": ("supplement_101", 1, True),
        "commission-station110": ("supplement_110", 1, True),
    }
    key, access, value = expected[mode]
    parent = "iec104-read-supplement-gi/Independent interrogation RTU" if mode.startswith("commission-station") else "Commissioned pumps/Bench actuators"
    if namespace != "urn:ng:commissioning:points" or path != f"{parent}/{key}":
        raise ValueError("Unexpected commissioning field")
    async with Client(endpoint, timeout=5) as client:
        index = await client.get_namespace_index(namespace)
        if not index:
            raise ValueError("Missing commissioned namespace")
        node = client.get_node(ua.NodeId(path, index))
        deadline = time.monotonic() + 10
        facts = None
        while time.monotonic() < deadline:
            values = await node.read_attributes([ua.AttributeIds.Value, ua.AttributeIds.AccessLevel,
                                                 ua.AttributeIds.UserAccessLevel])
            if len(values) != 3:
                raise RuntimeError("Incomplete target attributes")
            facts = dict(node=path, namespace=namespace, index=index, mode=mode,
                         status=[row.StatusCode.value for row in values],
                         values=[row.Value.Value if row.Value else None for row in values])
            if (facts["status"] == [0, 0, 0] and type(facts["values"][0]) is type(value)
                    and facts["values"] == [value, access, access]):
                print(json.dumps(facts), flush=True)
                return
            await asyncio.sleep(0.08)
        raise RuntimeError(f"Northward target did not reach the reviewed value and access: {facts}")


async def probe():
    endpoint, namespace, path, freshness = sys.argv[1:]
    if not sys.flags.isolated or not sys.dont_write_bytecode or sys.prefix == sys.base_prefix:
        raise RuntimeError("The independent peer requires an isolated -I -B virtual environment")
    print("NG_REFERENCE", json.dumps({
        "entry": sys.executable, "prefix": sys.prefix, "version": sys.version.split()[0],
        "cacheTag": sys.implementation.cache_tag, "isolated": bool(sys.flags.isolated),
        "noBytecode": sys.dont_write_bytecode, "library": asyncua.__version__,
        "modules": [asyncua.__file__, sys.modules["asyncua.client.client"].__file__,
                    sys.modules["asyncua.server.server"].__file__],
    }), file=sys.stderr, flush=True)
    target = re.fullmatch(r"opc\.tcp://127\.0\.0\.1:([1-9][0-9]{0,4})/", endpoint)
    if not target or int(target.group(1)) > 65535:
        raise ValueError("Only the owned loopback OPC UA server is permitted")
    if freshness.startswith("commission-"):
        await asyncio.wait_for(commissioned(endpoint, namespace, path, freshness), timeout=20)
        return
    if freshness in {"absent", "ungranted", "present", "write"}:
        await asyncio.wait_for(control(endpoint, namespace, path, freshness), timeout=25)
        return
    if (freshness not in {"current", "stale"} or namespace != "urn:ng:time:points"
            or path != "time-semantics-native/Clock provenance oracle/steady-value"):
        raise ValueError("Unexpected time observation")
    deadline = time.monotonic() + 20
    last_error = None
    while time.monotonic() < deadline:
        try:
            async with Client(endpoint, timeout=2) as client:
                index = await client.get_namespace_index(namespace)
                point = client.get_node(ua.NodeId(path, index))
                metadata = client.get_node(ua.NodeId(path + "/SampleMetadata", index))
                facts = json.loads(await metadata.read_value())
                if facts["freshness"] != freshness:
                    raise ValueError("Gateway has not published the expected freshness yet")
                parameters = ua.ReadParameters()
                parameters.TimestampsToReturn = ua.TimestampsToReturn.Both
                requested = ua.ReadValueId()
                requested.NodeId = point.nodeid
                requested.AttributeId = ua.AttributeIds.Value
                parameters.NodesToRead = [requested]
                value = (await client.uaclient.read(parameters))[0]
                print(json.dumps({
                    "sourceTimestamp": value.SourceTimestamp.isoformat() if value.SourceTimestamp else None,
                    "serverTimestamp": value.ServerTimestamp.isoformat() if value.ServerTimestamp else None,
                    "status": value.StatusCode.value,
                    "metadata": facts,
                }))
                return
        except (OSError, asyncio.TimeoutError, ValueError, ua.UaError) as error:
            last_error = error
            await asyncio.sleep(0.2)
    raise RuntimeError("Independent OPC UA time probe did not obtain a coherent sample") from last_error


asyncio.run(probe())
