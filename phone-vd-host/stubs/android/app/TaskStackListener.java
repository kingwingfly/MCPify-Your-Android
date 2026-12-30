package android.app;

import android.content.ComponentName;

public abstract class TaskStackListener implements ITaskStackListener {
    public void onTaskStackChanged() {}
    public void onTaskCreated(int taskId, ComponentName componentName) {}
    public void onTaskDisplayChanged(int taskId, int newDisplayId) {}
    public void onTaskMovedToFront(ActivityManager.RunningTaskInfo taskInfo) {}
    public void onTaskRemoved(int taskId) {}
}
