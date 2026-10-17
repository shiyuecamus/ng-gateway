use crate::app::control::CommandStatus;
use crate::app::format::write::HeaderWriter;
use crate::app::parse::parser::Response;
use crate::app::FunctionCode;
use crate::master::control::{CommandOutcome, ControlEvent, ControlOptions};
use crate::master::error::{CommandError, TaskError};
use crate::master::promise::Promise;
use crate::master::request::*;
use crate::master::tasks::{AppTask, NonReadTask, Task};

enum State {
    Select,
    Operate,
    DirectOperate,
}

pub(crate) struct CommandTask {
    state: State,
    headers: CommandHeaders,
    promise: Promise<Result<CommandOutcome, CommandError>>,
    pub(crate) control: ControlOptions,
}

impl From<CommandTask> for Task {
    fn from(value: CommandTask) -> Self {
        Task::App(AppTask::NonRead(NonReadTask::Command(value)))
    }
}

impl CommandMode {
    fn to_state(self) -> State {
        match self {
            CommandMode::DirectOperate => State::DirectOperate,
            CommandMode::SelectBeforeOperate => State::Select,
        }
    }
}

impl CommandTask {
    pub(crate) fn from_mode(
        mode: CommandMode,
        headers: CommandHeaders,
        promise: Promise<Result<CommandOutcome, CommandError>>,
        control: ControlOptions,
    ) -> Self {
        Self {
            state: mode.to_state(),
            headers,
            promise,
            control,
        }
    }

    fn new(
        state: State,
        headers: CommandHeaders,
        promise: Promise<Result<CommandOutcome, CommandError>>,
        control: ControlOptions,
    ) -> Self {
        Self {
            state,
            headers,
            promise,
            control,
        }
    }

    fn change_state(self, state: State) -> Self {
        Self::new(state, self.headers, self.promise, self.control)
    }

    pub(crate) fn wrap(self) -> NonReadTask {
        NonReadTask::Command(self)
    }

    pub(crate) fn function(&self) -> FunctionCode {
        match self.state {
            State::DirectOperate => FunctionCode::DirectOperate,
            State::Select => FunctionCode::Select,
            State::Operate => FunctionCode::Operate,
        }
    }

    pub(crate) fn write(&self, writer: &mut HeaderWriter) -> Result<(), scursor::WriteError> {
        self.headers.write(writer)
    }

    pub(crate) fn requester_closed(&self) -> bool {
        self.promise.is_closed()
    }

    pub(crate) fn on_task_error(self, err: TaskError) {
        self.promise.complete(Err(err.into()))
    }

    pub(crate) async fn handle(
        mut self,
        response: Response<'_>,
    ) -> Result<Option<NonReadTask>, TaskError> {
        let headers = match response.objects {
            Ok(x) => x,
            Err(err) => {
                self.promise
                    .complete(Err(TaskError::MalformedResponse(err).into()));
                return Err(TaskError::MalformedResponse(err));
            }
        };

        if response.header.iin.has_bad_request_error() && headers.iter().next().is_none() {
            let error = TaskError::RejectedByIin2(response.header.iin);
            self.promise.complete(Err(error.into()));
            return Err(error);
        }

        let items = match self.headers.compare(headers) {
            Ok(items) => items,
            Err(error) => {
                self.promise.complete(Err(error));
                return Err(TaskError::UnexpectedResponseHeaders);
            }
        };
        let outcome = CommandOutcome {
            function: self.function(),
            sequence: response.header.control.seq.value(),
            iin: response.header.iin,
            items,
        };
        if matches!(self.state, State::Select)
            && !outcome.iin.has_bad_request_error()
            && outcome
                .items
                .iter()
                .all(|item| item.status == CommandStatus::Success)
        {
            if let Err(error) = self.control.record(ControlEvent::Selected(outcome)).await {
                self.promise.complete(Err(error.into()));
                return Err(TaskError::ControlInterrupted);
            }
            Ok(Some(self.change_state(State::Operate).wrap()))
        } else {
            self.promise.complete(Ok(outcome));
            Ok(None)
        }
    }
}
