using System.Net;
using System.Runtime.InteropServices;
using System.Buffers.Binary;
using System.Text;
using EthernetIPSharp.Cip;
using EthernetIPSharp.Logix;
using EthernetIPSharp.Protocol;
var port = int.Parse(args[0], System.Globalization.CultureInfo.InvariantCulture);
var identity = new IdentityInfo { VendorId=1, DeviceType=14, ProductCode=55, MajorRevision=32, MinorRevision=11, SerialNumber=0xCAFE, ProductName="Owned Template reference" };
var tags = new TagDatabase();
var textType = tags.AddTemplate("IndependentText82", new TemplateMember("LEN", LogixDataTypes.DINT), new TemplateMember("DATA", LogixDataTypes.SINT, 82));
void Put(Tag tag, int offset, string text) {
    var bytes = Encoding.ASCII.GetBytes(text);
    tag.Write<int>(offset, bytes.Length);
    for (int i=0;i<bytes.Length;i++) tag.Write<byte>(offset+4+i, bytes[i]);
}
Put(tags.AddTag("Text",textType),0,"old");
Put(tags.AddTag("Rows",textType,elementCount:2),(int)textType.StructureSize,"second");
var outer = tags.AddTemplate("OuterHolder",new TemplateMember("Nested",(ushort)(0x8000|textType.InstanceId)));
Put(tags.AddTag("Outer",outer),0,"nested");
var programTextType = tags.AddTemplate("ProgramText16",new TemplateMember("LEN",LogixDataTypes.DINT),new TemplateMember("DATA",LogixDataTypes.SINT,16));
Put(tags.RegisterProgram("Main").AddTag("Text",programTextType),0,"program");
if (args.Contains("--scale")) {
    for(int i=0;i<1000;i++) tags.AddTag($"D{i}",LogixDataTypes.DINT);
    for(int i=0;i<16;i++) Put(tags.AddTag($"S{i}",textType),0,"scale");
}
var dispatcher = new LogixDispatcher(tags,identity);
// The original stack has no Controller class. Public CIP objects model the
// documented indicators; optional stdin fault injection is reference-only.
int generation = 1;
int armedChange = 0;
int controlWrites = 0;
var controller = new CipClass(0xAC,"Owned controller-change fixture",revision:1);
var instance = controller.CreateInstance(1);
foreach(var id in new ushort[]{1,2}) instance.AddAttribute(CipAttribute.Create(id,CipDataType.Uint,AttributeAccess.GetSingle,(ushort)1));
foreach(var id in new ushort[]{3,4,10}) instance.AddAttribute(CipAttribute.Create(id,CipDataType.Udint,AttributeAccess.GetSingle,(uint)1));
controller.AddInstanceService(new CipServiceDefinition(3,"Get_Attribute_List",(inst,request)=> {
    uint observedGeneration = (uint)Volatile.Read(ref generation);
    var input=request.Data.Span;
    if(input.Length<2) return CipServiceResponse.Error(request.ServiceCode,CipStatus.Error(0x13));
    int count=BinaryPrimitives.ReadUInt16LittleEndian(input);
    if(input.Length!=2+2*count) return CipServiceResponse.Error(request.ServiceCode,CipStatus.Error(0x13));
    var output=new byte[128];
    BinaryPrimitives.WriteUInt16LittleEndian(output,(ushort)count);int offset=2;
    for(int i=0;i<count;i++) {
        ushort id=BinaryPrimitives.ReadUInt16LittleEndian(input.Slice(2+i*2));
        var attr=inst.GetAttribute(id);
        if(attr is null) return CipServiceResponse.Error(request.ServiceCode,CipStatus.Error(0x14));
        BinaryPrimitives.WriteUInt16LittleEndian(output.AsSpan(offset),id); offset+=4;
        if (id is 3 or 4 or 10)
            attr = CipAttribute.Create(id, CipDataType.Udint, AttributeAccess.GetSingle, observedGeneration);
        offset+=attr.EncodeTo(output.AsSpan(offset));
    }
    return CipServiceResponse.Success(request.ServiceCode,output.AsMemory(0,offset));
}));
dispatcher.RegisterClass(controller);
void RecordAppliedWrite(Tag tag, TagChangeInfo change) {
    Console.WriteLine($"WRITE {Interlocked.Increment(ref controlWrites)}");
    if (Interlocked.Exchange(ref armedChange, 0) == 1)
        Console.WriteLine($"GENERATION {Interlocked.Increment(ref generation)}");
}
// Parent AnyTagChanged does not relay program-scope updates. Observe every
// concrete tag exactly once so scope-local effects cannot disappear from proof.
foreach (var tag in tags.AllTags.Concat(tags.AllPrograms.SelectMany(program => program.AllTags)))
    tag.ValueChanged += RecordAppliedWrite;
async Task ReadFaultCommands() {
    string? line;
    while ((line = await Console.In.ReadLineAsync()) is not null) {
        if (line == "ARM_CHANGE") {
            Interlocked.Exchange(ref armedChange, 1);
            Console.WriteLine("ARMED_CHANGE");
        }
    }
}
// Exactly one owned input task; the parent closes stdin and exit joins it.
Task inputOwner = args.Contains("--fault-stdin") ? Task.Run(ReadFaultCommands) : Task.CompletedTask;
var done=new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
using var interrupt=PosixSignalRegistration.Create(PosixSignal.SIGINT,c=>{c.Cancel=true;done.TrySetResult();});
using var terminate=PosixSignalRegistration.Create(PosixSignal.SIGTERM,c=>{c.Cancel=true;done.TrySetResult();});
await using var adapter=new EipAdapter(dispatcher,identity);
await adapter.ListenAsync(IPAddress.Loopback,port);
Console.WriteLine($"READY {port} handle={textType.StructureHandle} instance={textType.InstanceId} dataBytes={textType.StructureSize}");
await done.Task;
await inputOwner;
Console.WriteLine("STOPPED");
