use std::collections::HashMap;

use crate::fan_config::*;

pub fn default_fan_config() -> FanConfig {
    let mut strategies = HashMap::new();

    // 1. quiet
    strategies.insert(
        "quiet".to_string(),
        Strategy {
            order: 1,
            glyph: "plant-2".to_string(),
            fan_speed_update_frequency: 1.0,
            max_temp: 85,
            moving_average_interval: 5,
            speed_curve: vec![
                SpeedPoint {
                    temp: 0.0,
                    speed: 0.0,
                },
                SpeedPoint {
                    temp: 50.0,
                    speed: 0.0,
                },
                SpeedPoint {
                    temp: 60.0,
                    speed: 0.0,
                },
                SpeedPoint {
                    temp: 65.0,
                    speed: 0.0,
                },
                SpeedPoint {
                    temp: 70.0,
                    speed: 25.0,
                },
                SpeedPoint {
                    temp: 75.0,
                    speed: 40.0,
                },
                SpeedPoint {
                    temp: 80.0,
                    speed: 60.0,
                },
                SpeedPoint {
                    temp: 85.0,
                    speed: 100.0,
                },
            ],
        },
    );

    // 2. balanced
    strategies.insert(
        "balanced".to_string(),
        Strategy {
            order: 2,
            glyph: "balanced".to_string(),
            fan_speed_update_frequency: 1.0,
            max_temp: 90,
            moving_average_interval: 4,
            speed_curve: vec![
                SpeedPoint {
                    temp: 0.0,
                    speed: 0.0,
                },
                SpeedPoint {
                    temp: 50.0,
                    speed: 15.0,
                },
                SpeedPoint {
                    temp: 65.0,
                    speed: 25.0,
                },
                SpeedPoint {
                    temp: 70.0,
                    speed: 35.0,
                },
                SpeedPoint {
                    temp: 75.0,
                    speed: 50.0,
                },
                SpeedPoint {
                    temp: 85.0,
                    speed: 100.0,
                },
            ],
        },
    );

    // 3. performance
    strategies.insert(
        "performance".to_string(),
        Strategy {
            order: 3,
            glyph: "performance".to_string(),
            fan_speed_update_frequency: 0.5,
            max_temp: 95,
            moving_average_interval: 4,
            speed_curve: vec![
                SpeedPoint {
                    temp: 0.0,
                    speed: 15.0,
                },
                SpeedPoint {
                    temp: 40.0,
                    speed: 15.0,
                },
                SpeedPoint {
                    temp: 60.0,
                    speed: 30.0,
                },
                SpeedPoint {
                    temp: 70.0,
                    speed: 40.0,
                },
                SpeedPoint {
                    temp: 75.0,
                    speed: 80.0,
                },
                SpeedPoint {
                    temp: 85.0,
                    speed: 100.0,
                },
            ],
        },
    );

    // 4. extreme
    strategies.insert(
        "extreme".to_string(),
        Strategy {
            order: 4,
            glyph: "car-fan-filled".to_string(),
            fan_speed_update_frequency: 0.5,
            max_temp: 98,
            moving_average_interval: 3,
            speed_curve: vec![
                SpeedPoint {
                    temp: 0.0,
                    speed: 20.0,
                },
                SpeedPoint {
                    temp: 40.0,
                    speed: 30.0,
                },
                SpeedPoint {
                    temp: 50.0,
                    speed: 50.0,
                },
                SpeedPoint {
                    temp: 60.0,
                    speed: 100.0,
                },
            ],
        },
    );

    FanConfig {
        default_strategy: "quiet".to_string(),
        strategy_on_discharging: "".to_string(),
        strategies,
    }
}
