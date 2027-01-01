// Independent native OpenDNP3 oracle. Protocol encoding/state belong to the C++ library.
#include <opendnp3/DNP3Manager.h>
#include <opendnp3/outstation/DefaultOutstationApplication.h>
#include <opendnp3/outstation/IUpdateHandler.h>
#include <opendnp3/outstation/SimpleCommandHandler.h>
#include <opendnp3/outstation/UpdateBuilder.h>
#include <atomic>
#include <iostream>
#include <iomanip>
#include <chrono>
#include <mutex>
#include <string>
#include <thread>

using namespace opendnp3;
static std::mutex output;
static std::atomic<unsigned> selects{0}, operates{0}, restarts{0}, active{0};
static bool slowOperate = false;
static void record(const char* stage, unsigned index = 0, double value = 0, const ControlRelayOutputBlock* relay = nullptr) {
    std::lock_guard<std::mutex> lock(output);
    std::cout << std::setprecision(17) << "{\"stage\":\"" << stage << "\",\"index\":" << index << ",\"value\":" << value
              << ",\"selects\":" << selects << ",\"operates\":" << operates << ",\"restarts\":" << restarts
              << ",\"active\":" << active;
    if (relay) {
        std::cout << ",\"count\":" << static_cast<unsigned>(relay->count)
                  << ",\"onTimeMs\":" << relay->onTimeMS << ",\"offTimeMs\":" << relay->offTimeMS;
    }
    std::cout << "}" << std::endl;
}
class Listener final : public IChannelListener {
    void OnStateChange(ChannelState state) override {
        active = state == ChannelState::OPEN ? 1 : 0;
        record(state == ChannelState::OPEN ? "connected" : "connectionState");
    }
};
class Application final : public DefaultOutstationApplication {
    RestartMode WarmRestartSupport() const override { return RestartMode::SUPPORTED_DELAY_FINE; }
    RestartMode ColdRestartSupport() const override { return RestartMode::SUPPORTED_DELAY_FINE; }
    uint16_t WarmRestart() override { ++restarts; record("warmRestart"); return 25; }
    uint16_t ColdRestart() override { ++restarts; record("coldRestart"); return 50; }
};
class Commands final : public SimpleCommandHandler {
public:
    Commands() : SimpleCommandHandler(CommandStatus::SUCCESS) {}
    CommandStatus Select(const ControlRelayOutputBlock& command, uint16_t index) override {
        ++selects; record("selectCrob", index, command.rawCode, &command);
        return index == 0 ? CommandStatus::SUCCESS : CommandStatus::NOT_SUPPORTED;
    }
    CommandStatus Operate(const ControlRelayOutputBlock& command, uint16_t index, IUpdateHandler& handler, OperateType) override {
        ++operates; record("operateCrob", index, command.rawCode, &command);
        if (index > 1) return CommandStatus::NOT_SUPPORTED;
        const bool value = command.opType == OperationType::LATCH_ON || command.opType == OperationType::PULSE_ON;
        handler.Update(BinaryOutputStatus(value, Flags(0x01), DNPTime(3456)), index);
        if (slowOperate) std::this_thread::sleep_for(std::chrono::milliseconds(600));
        return CommandStatus::SUCCESS;
    }
    template <class T> CommandStatus selectAnalog(const T& command, uint16_t index) {
        ++selects; record("selectAnalog", index, command.value);
        return index == 0 ? CommandStatus::SUCCESS : CommandStatus::NOT_SUPPORTED;
    }
    template <class T> CommandStatus operateAnalog(const T& command, uint16_t index, IUpdateHandler& handler) {
        ++operates; record("operateAnalog", index, command.value);
        if (index != 0) return CommandStatus::NOT_SUPPORTED;
        handler.Update(AnalogOutputStatus(command.value, Flags(0x01), DNPTime(4567)), 0);
        if (slowOperate) std::this_thread::sleep_for(std::chrono::milliseconds(600));
        return CommandStatus::SUCCESS;
    }
#define ANALOG(TYPE) \
    CommandStatus Select(const TYPE& command, uint16_t index) override { return selectAnalog(command, index); } \
    CommandStatus Operate(const TYPE& command, uint16_t index, IUpdateHandler& handler, OperateType) override { return operateAnalog(command, index, handler); }
    ANALOG(AnalogOutputInt16)
    ANALOG(AnalogOutputInt32)
    ANALOG(AnalogOutputFloat32)
    ANALOG(AnalogOutputDouble64)
#undef ANALOG
};
int main(int argc, char** argv) {
    if (argc < 2 || argc > 3) return 2;
    if (argc == 3) {
        if (std::string(argv[2]) != "slow-operate") return 2;
        slowOperate = true;
    }
    const auto port = static_cast<uint16_t>(std::stoul(argv[1]));
    DNP3Manager manager(1);
    auto channel = manager.AddTCPServer("independent", LogLevels(0), ServerAcceptMode::CloseExisting, IPEndpoint("127.0.0.1", port), std::make_shared<Listener>());
    DatabaseConfig database(1);
    database.binary_output_status[1] = {};
    database.analog_input[0].svariation = StaticAnalogVariation::Group30Var6;
    database.analog_input[0].evariation = EventAnalogVariation::Group32Var8;
    database.analog_output_status[0].svariation = StaticAnalogOutputStatusVariation::Group40Var4;
    OutstationStackConfig config(database);
    config.outstation.eventBufferConfig = EventBufferConfig::AllTypes(64);
    config.outstation.params.allowUnsolicited = true;
    config.link.LocalAddr = 1; config.link.RemoteAddr = 2;
    config.link.KeepAliveTimeout = TimeDuration::Max();
    auto station = channel->AddOutstation("memory", std::make_shared<Commands>(), std::make_shared<Application>(), config);
    UpdateBuilder values;
    values.Update(Binary(true, Flags(0x01), DNPTime(1234)), 0);
    values.Update(Analog(12.34, Flags(0x41), DNPTime(2345)), 0);
    values.Update(Counter(0xfffffff0, Flags(0x01), DNPTime(1234)), 0);
    values.Update(DoubleBitBinary(DoubleBit::DETERMINED_ON, Flags(0x21), DNPTime(2345)), 0);
    values.Update(BinaryOutputStatus(false, Flags(0x01), DNPTime(3456)), 0);
    values.Update(AnalogOutputStatus(4.5, Flags(0x01), DNPTime(4567)), 0);
    const uint8_t text[] = {'a', 'b', 'c'};
    values.Update(OctetString(Buffer(text, 3)), 0);
    station->Apply(values.Build()); station->Enable();
    { std::lock_guard<std::mutex> lock(output); std::cout << "{\"port\":" << port << ",\"library\":\"OpenDNP3-3.1.2\"}" << std::endl; }
    std::string input;
    while (std::getline(std::cin, input)) { if (input == "stop") break; }
    manager.Shutdown(); record("closed");
    return 0;
}
