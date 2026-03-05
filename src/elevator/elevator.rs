use std::collections::HashSet;

use crate::messages::{
    Behaviour, Call, Direction, ElevStatus, MsgToCallManager, MsgToFsm, MsgToWorldView, NodeId,
};
use driver_rust::elevio::elev::{self, CAB, HALL_DOWN, HALL_UP};
use tokio::sync::mpsc;
use tokio::time::{Duration, sleep};

pub enum ElevatorState {
    Idle,
    Moving(Direction),
    DoorOpen(Direction),
    Stopped,
}

impl ElevatorState {
    pub fn behaviour(&self) -> Behaviour {
        match self {
            ElevatorState::Idle => Behaviour::Idle,
            ElevatorState::Moving(_) => Behaviour::Moving,
            ElevatorState::DoorOpen(_) => Behaviour::DoorOpen,
            ElevatorState::Stopped => Behaviour::Idle,
        }
    }

    pub fn direction(&self) -> Direction {
        match self {
            ElevatorState::Moving(dir) => *dir,
            ElevatorState::DoorOpen(dir) => *dir,
            _ => Direction::Stop,
        }
    }
}

#[derive(Debug, Clone)]
pub struct LocalElevatorStatus {
    pub floor: u8,
    pub direction: Direction,
    pub behaviour: Behaviour,
}

impl LocalElevatorStatus {
    pub fn new(floor: u8, direction: Direction, behaviour: Behaviour) -> Self {
        Self {
            floor,
            direction,
            behaviour,
        }
    }
}

pub async fn elevator_manager(
    driver: elev::Elevator,
    mut state: ElevatorState,
    mut current_floor: u8,
    mut rx: mpsc::Receiver<MsgToFsm>,
    tx_manager_msg: mpsc::Sender<MsgToCallManager>,
    tx_fsm_msg: mpsc::Sender<MsgToFsm>,
    tx_world_view_msg: mpsc::Sender<MsgToWorldView>,
) {
    let mut calls: HashSet<Call> = HashSet::new();
    // Tar imot events
    while let Some(msg) = rx.recv().await {
        match msg {
            MsgToFsm::AtFloor(floor) => {
                println!("AtFloor: {}", floor);
                current_floor = floor;
                driver.floor_indicator(floor);

                if should_stop(&calls, floor, state.direction()) {
                    driver.motor_direction(elev::DIRN_STOP);
                    driver.door_light(true);

                    let dir = state.direction();
                    println!("{:?}", dir);

                    state = ElevatorState::DoorOpen(dir);

                    send_elevator_status_update(current_floor, &state, &tx_world_view_msg).await;

                    let finished = collect_finished(&calls, floor, dir);

                    for call in finished {
                        println!("Finished call: {}", call);
                        calls.remove(&call);
                        let _ = tx_manager_msg
                            .send(MsgToCallManager::FinishedCall(call))
                            .await;
                    }

                    start_door_timer(tx_fsm_msg.clone());
                }
            }
            MsgToFsm::AddCall(call) => match state {
                ElevatorState::Idle | ElevatorState::Moving(_) => {
                    if calls.insert(call.clone()) {
                        println!("Call added: {}", call);
                        if call.floor == current_floor {
                            driver.door_light(true);
                            state = ElevatorState::DoorOpen(Direction::Stop);
                            start_door_timer(tx_fsm_msg.clone());
                            println!("Finished call: {}", call);
                            let _ = tx_manager_msg
                                .send(MsgToCallManager::FinishedCall(call))
                                .await;

                            calls.remove(&call);
                        } else if call.floor > current_floor {
                            driver.motor_direction(elev::DIRN_UP);
                            state = ElevatorState::Moving(Direction::Up);
                        } else {
                            driver.motor_direction(elev::DIRN_DOWN);
                            state = ElevatorState::Moving(Direction::Down);
                        }
                        send_elevator_status_update(current_floor, &state, &tx_world_view_msg)
                            .await;
                    }
                }
                ElevatorState::DoorOpen(_) => {
                    match call.call_type {
                        CAB => {
                            if calls.insert(call.clone()) {
                                println!("Call added: {}", call);

                                if call.floor == current_floor {
                                    start_door_timer(tx_fsm_msg.clone());
                                    println!("Finished call: {}", call);

                                    let _ = tx_manager_msg
                                        .send(MsgToCallManager::FinishedCall(call.clone()))
                                        .await;
                                    calls.remove(&call);
                                }
                            }
                        }

                        HALL_UP | HALL_DOWN => {
                            continue;
                        }

                        _ => {}
                    }
                }
                _ => {}
            },
            MsgToFsm::DoorTimeout => {
                driver.door_light(false);

                let dir = choose_next_direction(&calls, current_floor, state.direction());

                match dir {
                    Direction::Up => {
                        driver.motor_direction(elev::DIRN_UP);
                        state = ElevatorState::Moving(Direction::Up);
                    }

                    Direction::Down => {
                        driver.motor_direction(elev::DIRN_DOWN);
                        state = ElevatorState::Moving(Direction::Down);
                    }

                    Direction::Stop => {
                        state = ElevatorState::Idle;
                    }
                }

                send_elevator_status_update(current_floor, &state, &tx_world_view_msg).await;
            }
        }
    }
}

fn start_door_timer(tx: mpsc::Sender<MsgToFsm>) {
    tokio::spawn(async move {
        sleep(Duration::from_secs(3)).await;
        let _ = tx.send(MsgToFsm::DoorTimeout).await;
    });
}

fn should_stop(calls: &HashSet<Call>, floor: u8, direction: Direction) -> bool {
    calls.iter().any(|c| {
        c.floor == floor
            && match c.call_type {
                CAB => true,

                HALL_UP => {
                    direction == Direction::Up || !calls_in_direction(calls, floor, Direction::Up)
                }

                HALL_DOWN => {
                    direction == Direction::Down
                        || !calls_in_direction(calls, floor, Direction::Down)
                }

                _ => false,
            }
    })
}

fn collect_finished(calls: &HashSet<Call>, floor: u8, direction: Direction) -> HashSet<Call> {
    calls
        .iter()
        .filter(|c| {
            c.floor == floor
                && match c.call_type {
                    CAB => true,
                    HALL_UP => {
                        direction == Direction::Up
                            || !calls_in_direction(calls, floor, Direction::Up)
                    }

                    HALL_DOWN => {
                        direction == Direction::Down
                            || !calls_in_direction(calls, floor, Direction::Down)
                    }
                    _ => false,
                }
        })
        .cloned()
        .collect()
}

fn choose_next_direction(
    calls: &HashSet<Call>,
    current_floor: u8,
    current_dir: Direction,
) -> Direction {
    match current_dir {
        Direction::Up => {
            if calls.iter().any(|c| c.floor > current_floor) {
                Direction::Up
            } else if calls.iter().any(|c| c.floor < current_floor) {
                Direction::Down
            } else {
                Direction::Stop
            }
        }

        Direction::Down => {
            if calls.iter().any(|c| c.floor < current_floor) {
                Direction::Down
            } else if calls.iter().any(|c| c.floor > current_floor) {
                Direction::Up
            } else {
                Direction::Stop
            }
        }

        Direction::Stop => {
            if calls.iter().any(|c| c.floor > current_floor) {
                Direction::Up
            } else if calls.iter().any(|c| c.floor < current_floor) {
                Direction::Down
            } else {
                Direction::Stop
            }
        }
    }
}

async fn send_elevator_status_update(
    floor: u8,
    state: &ElevatorState,
    tx_world_view_msg: &mpsc::Sender<MsgToWorldView>,
) {
    let status = LocalElevatorStatus::new(floor, state.direction(), state.behaviour());

    let _ = tx_world_view_msg
        .send(MsgToWorldView::UpdateLocalElevStatus(status))
        .await;
}

fn calls_in_direction(calls: &HashSet<Call>, current_floor: u8, dir: Direction) -> bool {
    match dir {
        Direction::Up => calls.iter().any(|c| c.floor > current_floor),
        Direction::Down => calls.iter().any(|c| c.floor < current_floor),
        Direction::Stop => false,
    }
}
