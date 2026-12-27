export function visibleScanRange(scan) {
  if (!scan || scan.mode !== 'radar') {
    return 0;
  }
  const range = Number(scan.max_range);
  return Number.isFinite(range) && range > 0 ? range : 0;
}

export function radarSensorPose(scan) {
  const pose = scan?.sensor_pose;
  if (!pose || ![pose.x, pose.y, pose.heading].every(Number.isFinite)) {
    throw new Error('radar scan requires a finite world-frame sensor_pose');
  }
  return { x: pose.x, y: pose.y, heading: pose.heading };
}

export function projectRadarPose(sensor, robot, projectedRobot) {
  // Apply the same motion as the body to the sensor's world-frame mount offset.
  const turn = projectedRobot.heading - (robot.heading ?? 0);
  const dx = sensor.x - robot.x;
  const dy = sensor.y - robot.y;
  const cos = Math.cos(turn);
  const sin = Math.sin(turn);
  return {
    x: projectedRobot.x + cos * dx - sin * dy,
    y: projectedRobot.y + sin * dx + cos * dy,
    heading: sensor.heading + turn,
  };
}

export function radarDetectionWorldPoint(detection, sensorPose) {
  if (!Number.isFinite(detection?.bearing_deg) || !Number.isFinite(detection?.distance) || detection.distance < 0) {
    throw new Error('radar detection requires a finite bearing and nonnegative distance');
  }
  const angle = sensorPose.heading + detection.bearing_deg * Math.PI / 180;
  return {
    x: sensorPose.x + Math.cos(angle) * detection.distance,
    y: sensorPose.y + Math.sin(angle) * detection.distance,
  };
}
